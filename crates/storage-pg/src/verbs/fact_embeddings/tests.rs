// Raw-owner write behavior tests live in-crate: `insert_embedding` is
// `pub(crate)` (below the proof gate), so
// external test binaries cannot reach them without a forgeable-proof surface.
#[cfg(test)]
mod pg_tests {
    use std::sync::Arc;

    use proxiima_core::embedding::{
        EmbeddingClient, EmbeddingInputRefusal, EmbeddingRuntimePolicy, LlmError,
    };
    use proxiima_core::storage_ports::{
        EmbeddingWrite, EmbeddingWritePort, EmbeddingWriteProof, OwnerTransferPort,
        OwnerWritePermit,
    };
    use proxiima_core::test_fixtures::authenticated_context;
    use proxiima_core::test_fixtures::owner_fixture;
    use proxiima_core::verbs::fact_ingest::{FactReceiptDraft, FactWriteCommand};
    use proxiima_core::verbs::schema::MemoryEmbedUnit;
    use proxiima_core::{
        AuthPath, AuthzContext, Engine, EntityId, EntityKind, FactIngestPort, GroupId,
        InputContractId, MemoryKind, MemoryTarget, OwnerId, ProtocolError, SchemaId, SchemaVersion,
        SourceId, SpiiceRegistry, StorageError,
    };
    use proxiima_pg_testkit::drop_db;
    use uuid::Uuid;

    use proxiima_core::EmbeddableEntityRef;
    use proxiima_core::embedding::{EmbeddingDim, SingleClientRouter};
    use proxiima_core::embedding::{MIN_EMBED_INPUT_CAP_CHARS, PASSAGE_CHARS};
    use proxiima_core::lexical_language::LEXICAL_LANGUAGE_DEPLOYMENT_DEFAULT;
    use proxiima_core::{
        AgentDerivationV1, DerivationIdentity, DerivedMemory, MemoryId, OperatorId, SeriesHandle,
    };
    use proxiima_core::{EmbeddingJobClaim, EmbeddingJobPort, EmbeddingSpace, SpaceVector};

    use super::super::{
        EmbeddingHeadWrite, EmbeddingReconcileOptions, EmbeddingReconcileScope,
        claim_pending_embedding_jobs, complete_embedding_job, count_embedding_job_status,
        embedding_ann_observability, fail_embedding_job, fail_embedding_job_permanently,
        insert_embeddings, load_embedding_text, load_embedding_texts, reclaim_stale_embedding_jobs,
        reconcile_embeddings, release_embedding_jobs,
    };
    use crate::VectorStorage;
    use crate::test_fixtures::fresh_pg;
    use crate::verbs::forget::forget_memory;

    #[tokio::test]
    async fn startup_pages_past_removed_owners() -> Result<(), Box<dyn std::error::Error>> {
        let (pg, _db) = fresh_pg("startup_pages").await;
        let platform = pg.platform_scope_for_host();
        let pool = pg.pool_for_tests();
        let owners =
            [1, 2, 3].map(|n| OwnerId::from(proxiima_core::UserId::new(Uuid::from_u128(n))));
        for owner in owners {
            crate::test_fixtures::create_user(pool, owner.as_user()).await?;
        }
        sqlx::query("INSERT INTO proxiima_core.removed_owners (owner_id) VALUES ($1)")
            .bind(owners[1].into_inner())
            .execute(pool)
            .await?;
        let first = super::super::embedding_owner_page(&platform, None, 1).await?;
        assert_eq!(first, [owners[0]]);
        let next = super::super::embedding_owner_page(&platform, first.first().copied(), 1).await?;
        assert_eq!(next, [owners[2]]);
        Ok(())
    }

    // Memory fixture shorthand around the production entity-based writer.
    async fn insert_memory_embedding(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        owner: &OwnerId,
        entity_kind: MemoryKind,
        memory_id: MemoryId,
        vectors: &[SpaceVector],
    ) -> Result<proxiima_core::EmbeddingWriteOutcome, StorageError> {
        let written = insert_embeddings(
            tx,
            &[EmbeddingHeadWrite {
                owner,
                entity: EmbeddableEntityRef::Memory {
                    kind: entity_kind,
                    memory_id,
                },
                vectors,
            }],
        )
        .await?;
        Ok(written[0])
    }

    fn core_embed_units() -> Vec<MemoryEmbedUnit> {
        SpiiceRegistry::new()
            .freeze_or_panic_for_tests()
            .embed_units()
            .to_vec()
    }

    const EMBEDDING_DIM: usize = EmbeddingDim::D1024.width();

    /// The space every stub client here embeds in.
    static STUB_SPACE: std::sync::LazyLock<EmbeddingSpace> =
        std::sync::LazyLock::new(|| EmbeddingSpace::new("stub-fact-embed", EmbeddingDim::D1024));

    fn stub_vector(values: Vec<f32>) -> SpaceVector {
        SpaceVector::new(STUB_SPACE.clone(), values).expect("1024-wide test vector")
    }

    /// Every Owner routed to `client`.
    fn routed(client: impl EmbeddingClient + 'static) -> Arc<SingleClientRouter> {
        Arc::new(SingleClientRouter::bind(Arc::new(client)).expect("stub clients embed in a lane"))
    }

    fn stale_claim_seconds() -> i64 {
        EmbeddingRuntimePolicy::default().stale_claim_timeout_seconds()
    }

    /// The operator read of a store that keeps its vectors in pgvector.
    async fn local_observability(
        platform: &crate::PgPlatformScope,
    ) -> Result<proxiima_core::EmbeddingAnnObservability, proxiima_core::StorageError> {
        embedding_ann_observability(platform, stale_claim_seconds(), VectorStorage::Local).await
    }

    fn padded_embedding(prefix: [f32; 3]) -> Vec<f32> {
        let mut embedding = vec![0.0; EMBEDDING_DIM];
        embedding[..prefix.len()].copy_from_slice(&prefix);
        embedding
    }

    #[derive(Debug)]
    struct RecordingBatchEmbedding {
        batch_widths: Arc<std::sync::Mutex<Vec<usize>>>,
    }

    #[async_trait::async_trait]
    impl EmbeddingClient for RecordingBatchEmbedding {
        async fn embed(&self, _text: &str) -> Result<Vec<f32>, LlmError> {
            Ok(padded_embedding([0.2, 0.3, 0.4]))
        }

        async fn embed_many(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, LlmError> {
            self.batch_widths
                .lock()
                .expect("test lock is not poisoned")
                .push(texts.len());
            Ok(texts
                .iter()
                .map(|_| padded_embedding([0.2, 0.3, 0.4]))
                .collect())
        }

        fn batches_requests(&self) -> bool {
            true
        }

        fn model_id(&self) -> &'static str {
            "stub-fact-embed"
        }

        fn dim(&self) -> usize {
            EMBEDDING_DIM
        }
    }

    fn fact_draft(label: &str) -> FactWriteCommand {
        FactWriteCommand {
            schema_id: SchemaId::new("proxiima-test/fact-embedding-v1".into()),
            schema_version: SchemaVersion::new(1),
            handle: None,
            source_id: None,
            ingest_key: None,
            payload: label.as_bytes().to_vec(),
            rendered_text: Some(label.to_string()),
            lexical_language: None,
            receipt: Some(FactReceiptDraft {
                source_id: SourceId::new("proxiima-test/fact-embedding"),
            }),
            occurred_at: None,
            citation: None,
            additional_references: Vec::new(),
            refs: Vec::new(),
            blob_id: None,
            kind: proxiima_core::MemoryKind::Fact,
            request: None,
        }
    }

    async fn owner_fact_write_permit(owner: &OwnerId) -> Result<OwnerWritePermit, StorageError> {
        let user_id = owner.as_user();
        let engine = Engine::new_or_panic_for_tests(
            SpiiceRegistry::new().freeze_or_panic_for_tests(),
            proxiima_core::StoragePorts::rejecting_for_tests(),
        );
        let authz = authenticated_context(AuthzContext::for_subject(user_id, AuthPath::HostBearer));
        engine
            .authorize_owner_write(&authz, owner, MemoryKind::Fact)
            .await
            .map_err(|err| StorageError::Internal(err.to_string()))
    }

    const AGENT_NOTE: &str = "proxiima_core.agent_note_v1";

    /// A note Fact and its sidecar row, in one admission that DECLARES the
    /// table. `ingest_fact_atomic` declares none, so a note row hung off one
    /// is a row `forget` and the owner inverse can never reach — which
    /// `assert_memory_declares_sidecar` refuses.
    async fn ingest_note_fact(
        pg: &crate::PgStorage,
        owner: &OwnerId,
        draft: &FactWriteCommand,
        embedding_spaces: &proxiima_core::WriteSpaces,
        title: &str,
        body: &str,
    ) -> Result<proxiima_core::verbs::fact_ingest::FactIngestOutcome, StorageError> {
        let authorized = proxiima_core::verbs::fact_ingest::AuthorizedFactWrite::new_for_tests(
            OwnerWritePermit::new_for_tests(*owner, MemoryKind::Fact),
            draft.clone(),
            Some(AGENT_NOTE.to_owned()),
            Vec::new(),
        );
        // The sidecar closure may borrow nothing shorter than the
        // transaction, so the row's text goes in owned.
        let (title, body) = (title.to_owned(), body.to_owned());
        let mut tx = pg
            .pool_for_tests()
            .begin()
            .await
            .map_err(crate::error::map_err)?;
        let route = super::super::admit_route_revision_tx(&mut tx, owner, embedding_spaces).await?;
        let outcome = crate::verbs::fact_ingest::ingest_authorized_fact_in_tx(
            &mut tx,
            &mut crate::verbs::fact_ingest::SessionWriteCache::default(),
            &route,
            pg.sidecars(),
            &authorized,
            crate::verbs::fact_ingest::FactAdmissionInput {
                embedding_spaces,
                store_number: 1,
                natural_key: None,
                sidecar_tables: &[AGENT_NOTE.to_owned()],
                scopes: &[],
                publication: None,
                uuid_generator: pg.uuid_generator(),
            },
            move |tx, outcome| {
                Box::pin(async move {
                    // Raw INSERT: needs a builder for a note with embedding spaces and a receipt (TestNote takes neither; the typed ingest is `ingest_authorized_fact`).
                    sqlx::query(
                        "INSERT INTO proxiima_core.agent_note_v1 (t, note_id, title, body)
                         VALUES ($1, $2, $3, $4)",
                    )
                    .bind(outcome.memory_id.into_inner())
                    .bind(Uuid::now_v7())
                    .bind(title)
                    .bind(body)
                    .execute(&mut **tx)
                    .await
                    .map_err(crate::error::map_err)?;
                    Ok(())
                })
            },
        )
        .await?;
        route.persist(&mut tx).await?;
        tx.commit().await.map_err(crate::error::map_err)?;
        Ok(outcome)
    }

    async fn load_embedding_head_version(
        pool: &sqlx::PgPool,
        entity_kind: EntityKind,
        entity_id: Uuid,
        model_id: &str,
    ) -> Result<Option<i32>, sqlx::Error> {
        let _ = entity_kind;
        sqlx::query_scalar(
            "SELECT embedding_version
               FROM proxiima_core.embedding_heads
              WHERE entity_id = $1
                AND model_id = $2",
        )
        .bind(entity_id)
        .bind(model_id)
        .fetch_optional(pool)
        .await
    }

    async fn count_fact_embeddings(
        pool: &sqlx::PgPool,
        memory_id: proxiima_core::MemoryId,
    ) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT count(*)::bigint
               FROM proxiima_core.embeddings
              WHERE entity_id = $1
                AND model_id = 'stub-fact-embed'",
        )
        .bind(memory_id.into_inner())
        .fetch_one(pool)
        .await
    }

    async fn assert_chunk_ordinals(
        pool: &sqlx::PgPool,
        memory_id: MemoryId,
        count: usize,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let ordinals: Vec<i32> = sqlx::query_scalar(
            "SELECT chunk_ordinal FROM proxiima_core.embeddings
              WHERE entity_id = $1 ORDER BY chunk_ordinal",
        )
        .bind(memory_id.into_inner())
        .fetch_all(pool)
        .await?;
        assert_eq!(ordinals, (0..i32::try_from(count)?).collect::<Vec<_>>());
        Ok(())
    }

    #[tokio::test]
    async fn embedding_chunks_publish_atomically_in_text_order()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_chunks").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let owner = owner_fixture();
            let permit = owner_fact_write_permit(&owner).await?;
            let memory = pg
                .ingest_fact_atomic(&permit, &fact_draft("chunks"), None)
                .await?;
            let pool = pg.pool_for_tests();
            let vectors: Vec<_> = [0.1, 0.2, 0.3]
                .into_iter()
                .map(|value| stub_vector(padded_embedding([value, 0.0, 0.0])))
                .collect();
            let mut tx = pool.begin().await?;
            let outcome = insert_memory_embedding(
                &mut tx,
                &owner,
                MemoryKind::Fact,
                memory.memory_id,
                &vectors,
            )
            .await?;
            assert_eq!(outcome.embedding_version, 1);
            assert_eq!(count_fact_embeddings(pool, memory.memory_id).await?, 0);
            assert_eq!(
                load_embedding_head_version(
                    pool,
                    EntityKind::Fact,
                    memory.memory_id.into_inner(),
                    "stub-fact-embed"
                )
                .await?,
                None,
                "neither chunks nor head are visible before commit"
            );
            tx.commit().await?;
            assert_chunk_ordinals(pool, memory.memory_id, vectors.len()).await?;
            let stored: Vec<Vec<f32>> = sqlx::query_scalar(
                "SELECT vec::real[] FROM proxiima_core.embeddings
                  WHERE entity_id = $1 ORDER BY chunk_ordinal",
            )
            .bind(memory.memory_id.into_inner())
            .fetch_all(pool)
            .await?;
            assert_eq!(
                stored,
                vectors
                    .iter()
                    .map(|vector| vector.values().to_vec())
                    .collect::<Vec<_>>()
            );
            let coverage = super::super::embedding_coverage(
                pool,
                &platform,
                &crate::vector_index::StoreVectors::Local,
                &owner,
                std::slice::from_ref(&*STUB_SPACE),
                &[],
                None,
            )
            .await?;
            assert_eq!(coverage.len(), 1);
            assert_eq!(
                (
                    coverage[0].1.embeddable,
                    coverage[0].1.embedded,
                    coverage[0].1.vectors
                ),
                (1, 1, 3)
            );
            assert_eq!(
                reconcile_embeddings(pool, &platform, missing_only(100), stale_claim_seconds())
                    .await?
                    .enqueued,
                0
            );
            let observability = local_observability(&platform).await?;
            assert_eq!(
                (
                    observability.embedding_rows,
                    observability.embedding_head_rows
                ),
                (3, 1)
            );
            let canary = observability
                .recall_canary
                .expect("stored chunks produce a canary");
            assert_eq!(
                (canary.exact_count, canary.ann_count, canary.overlap_count),
                (3, 3, 3)
            );
            assert_eq!(canary.sample_count, 1);
            assert_eq!(canary.strata.len(), 1);
            assert_eq!(canary.strata[0].sample_count, 1);
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    #[tokio::test]
    async fn invalid_later_embedding_chunk_preserves_the_complete_head()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_chunks").await;
        let _platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let owner = owner_fixture();
            let permit = owner_fact_write_permit(&owner).await?;
            let memory = pg
                .ingest_fact_atomic(&permit, &fact_draft("chunks"), None)
                .await?;
            let pool = pg.pool_for_tests();
            let valid = stub_vector(padded_embedding([0.1, 0.2, 0.3]));
            let mut tx = pool.begin().await?;
            insert_memory_embedding(
                &mut tx,
                &owner,
                MemoryKind::Fact,
                memory.memory_id,
                std::slice::from_ref(&valid),
            )
            .await?;
            tx.commit().await?;
            let wrong_space = SpaceVector::new(
                EmbeddingSpace::new("other-model", EmbeddingDim::D1024),
                valid.values().to_vec(),
            )?;
            let nonfinite = stub_vector(padded_embedding([0.1, f32::NAN, 0.3]));
            for vectors in [
                vec![],
                vec![valid.clone(), wrong_space],
                vec![valid.clone(), nonfinite],
            ] {
                let mut tx = pool.begin().await?;
                let error = insert_memory_embedding(
                    &mut tx,
                    &owner,
                    MemoryKind::Fact,
                    memory.memory_id,
                    &vectors,
                )
                .await
                .expect_err("invalid full version must fail");
                assert!(
                    matches!(error, StorageError::ConstraintViolation(_)),
                    "{error}"
                );
                tx.commit().await?;
                assert_eq!(count_fact_embeddings(pool, memory.memory_id).await?, 1);
                assert_eq!(
                    load_embedding_head_version(
                        pool,
                        EntityKind::Fact,
                        memory.memory_id.into_inner(),
                        "stub-fact-embed"
                    )
                    .await?,
                    Some(1)
                );
            }
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    #[tokio::test]
    async fn later_chunk_sql_failure_rolls_back_the_version()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_chunks").await;
        let _platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let owner = owner_fixture();
            let permit = owner_fact_write_permit(&owner).await?;
            let memory = pg
                .ingest_fact_atomic(&permit, &fact_draft("chunks"), Some("stub-fact-embed"))
                .await?;
            let pool = pg.pool_for_tests();
            let claims = claim_pending_embedding_jobs(pool, 1, &[], &[]).await?;
            assert_eq!(claims.len(), 1);
            let claim = &claims[0];
            let mut first = pool.begin().await?;
            insert_memory_embedding(
                &mut first,
                &owner,
                MemoryKind::Fact,
                memory.memory_id,
                &[stub_vector(padded_embedding([0.1, 0.2, 0.3]))],
            )
            .await?;
            first.commit().await?;
            sqlx::query(
                "ALTER TABLE proxiima_core.embeddings
                 ADD CONSTRAINT fail_later_chunk
                 CHECK (embedding_version = 1 OR chunk_ordinal <> 1)",
            )
            .execute(pool)
            .await?;
            let entity = EmbeddableEntityRef::Memory {
                kind: MemoryKind::Fact,
                memory_id: memory.memory_id,
            };
            let vectors = vec![stub_vector(padded_embedding([0.4, 0.5, 0.6])); 2];
            let error = pg
                .insert_embedding(
                    &owner,
                    entity,
                    &vectors,
                    None,
                    EmbeddingWriteProof::for_claim_for_tests(claim),
                )
                .await
                .expect_err("the second chunk must fail after the first was inserted");
            assert!(error.to_string().contains("fail_later_chunk"), "{error}");
            assert_eq!(count_fact_embeddings(pool, memory.memory_id).await?, 1);
            assert_eq!(
                load_embedding_head_version(
                    pool,
                    EntityKind::Fact,
                    memory.memory_id.into_inner(),
                    "stub-fact-embed"
                )
                .await?,
                Some(1),
                "a failed version leaves neither partial chunks nor a new head"
            );
            assert_eq!(
                job_state(pool, memory.memory_id.into_inner()).await?.0,
                "processing",
                "the claim is completed with the version or not at all"
            );
            sqlx::query("ALTER TABLE proxiima_core.embeddings DROP CONSTRAINT fail_later_chunk")
                .execute(pool)
                .await?;
            let retried = pg
                .insert_embedding(
                    &owner,
                    entity,
                    &vectors,
                    None,
                    EmbeddingWriteProof::for_claim_for_tests(claim),
                )
                .await?;
            assert_eq!(retried.embedding_version, 2);
            assert_eq!(count_fact_embeddings(pool, memory.memory_id).await?, 2);
            assert!(
                job_state(pool, memory.memory_id.into_inner())
                    .await
                    .is_err(),
                "the version that landed completed its job"
            );
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    #[tokio::test]
    async fn embedding_space_purge_limits_chunk_rows() -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_chunks").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let owner = owner_fixture();
            let permit = owner_fact_write_permit(&owner).await?;
            let memory = pg
                .ingest_fact_atomic(&permit, &fact_draft("chunks"), None)
                .await?;
            let pool = pg.pool_for_tests();
            let vectors = vec![stub_vector(padded_embedding([0.1, 0.2, 0.3])); 3];
            let mut tx = pool.begin().await?;
            insert_memory_embedding(
                &mut tx,
                &owner,
                MemoryKind::Fact,
                memory.memory_id,
                &vectors,
            )
            .await?;
            tx.commit().await?;
            let purged =
                super::super::purge_embedding_spaces(pool, &platform, &owner, &[], 2, None).await?;
            assert_eq!(
                purged.vectors, 2,
                "the row limit counts chunks, not versions"
            );
            assert_eq!(count_fact_embeddings(pool, memory.memory_id).await?, 1);
            let purged =
                super::super::purge_embedding_spaces(pool, &platform, &owner, &[], 2, None).await?;
            assert_eq!(purged.vectors, 1);
            assert_eq!(count_fact_embeddings(pool, memory.memory_id).await?, 0);
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// The Fact `memory_id` as a job names it.
    const fn fact(memory_id: MemoryId) -> EmbeddableEntityRef {
        EmbeddableEntityRef::Memory {
            kind: MemoryKind::Fact,
            memory_id,
        }
    }

    /// The memory `claim` is of.
    fn claimed_memory(claim: &EmbeddingJobClaim) -> MemoryId {
        match claim.entity {
            EmbeddableEntityRef::Memory { memory_id, .. } => memory_id,
            EmbeddableEntityRef::Goal(goal) => panic!("the job is of the Goal {goal:?}"),
        }
    }

    async fn insert_claimed_fact_embedding(
        pg: &crate::PgStorage,
        claim: &proxiima_core::EmbeddingJobClaim,
        prefix: [f32; 3],
    ) -> Result<proxiima_core::EmbeddingWriteOutcome, StorageError> {
        pg.insert_embedding(
            &claim.owner,
            claim.entity,
            &[
                SpaceVector::new(claim.space.clone(), padded_embedding(prefix))
                    .expect("1024-wide test vector"),
            ],
            None,
            EmbeddingWriteProof::for_claim_for_tests(claim),
        )
        .await
    }

    /// `(status, last_error, claimed_at IS NULL)` for one entity's job.
    async fn job_state(
        pool: &sqlx::PgPool,
        entity_id: Uuid,
    ) -> Result<(String, Option<String>, bool), sqlx::Error> {
        sqlx::query_as(
            "SELECT status::text, last_error, claimed_at IS NULL
               FROM proxiima_core.embedding_jobs
              WHERE entity_id = $1",
        )
        .bind(entity_id)
        .fetch_one(pool)
        .await
    }

    async fn job_claim_token(
        pool: &sqlx::PgPool,
        entity_id: Uuid,
    ) -> Result<Option<Uuid>, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT claim_token
               FROM proxiima_core.embedding_jobs
              WHERE entity_id = $1",
        )
        .bind(entity_id)
        .fetch_one(pool)
        .await
    }

    fn missing_only(limit: i64) -> EmbeddingReconcileOptions<'static> {
        EmbeddingReconcileOptions {
            space: &STUB_SPACE,
            owners: None,
            scope: EmbeddingReconcileScope::MissingOnly,
            limit: Some(limit),
            route_revision: None,
            non_embeddable_schemas: &[],
        }
    }

    /// Heads that need a job, seeded below the write path: `count` heads of
    /// one owner, each with the memory row the reconcile reads.
    async fn seed_uncovered_heads(
        pool: &sqlx::PgPool,
        owner: &OwnerId,
        count: i32,
    ) -> Result<(), sqlx::Error> {
        let mut tx = pool.begin().await?;
        sqlx::query(
            "LOCK TABLE proxiima_core.memory, proxiima_core.goal IN SHARE ROW EXCLUSIVE MODE",
        )
        .execute(&mut *tx)
        .await?;
        // Raw INSERT on purpose: bulk volume, thousands of heads in one locked transaction, which the one-memory-per-call write path cannot produce.
        sqlx::query(
            "INSERT INTO proxiima_core.owners (owner_id, kind)
             VALUES ($1, 'group') ON CONFLICT DO NOTHING",
        )
        .bind(owner.into_inner())
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
             SELECT uuidv7(), 'fact', 'core/agent-note-v1', $1, uuidv7()
               FROM generate_series(1, $2)",
        )
        .bind(owner.into_inner())
        .bind(count)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO proxiima_core.memory
                 (handle, t, kind, owner_id, schema_id, sidecar_tables, occurred_at, \"by\", via)
             SELECT h.handle, h.t, 'fact', $1, h.schema_id,
                    ARRAY['proxiima_core.agent_note_v1'], uuid_extract_timestamp(h.t),
                    '00000000-0000-0000-0000-000000000509'::uuid, NULL
               FROM proxiima_core.memory_head h
              WHERE h.owner_id = $1
                AND NOT EXISTS (SELECT 1 FROM proxiima_core.memory m WHERE m.t = h.t)",
        )
        .bind(owner.into_inner())
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO proxiima_core.agent_note_v1 (t, note_id, title, body, tags)
             SELECT m.t, uuidv7(), 'note', 'body', '{}'
               FROM proxiima_core.memory m
              WHERE m.owner_id = $1
                AND NOT EXISTS (SELECT 1 FROM proxiima_core.agent_note_v1 s WHERE s.t = m.t)",
        )
        .bind(owner.into_inner())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// The reconcile reads the heads a page at a time, and a page boundary
    /// loses and repeats none: every uncovered head gets one job, and a limit
    /// that falls inside a page stops exactly there (#491).
    #[tokio::test]
    async fn reconcile_pages_across_the_heads_without_losing_any()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_embed").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owner = owner_fixture();
            seed_uncovered_heads(pool, &owner, 4_500).await?;

            let capped =
                reconcile_embeddings(pool, &platform, missing_only(2_500), stale_claim_seconds())
                    .await?;
            assert_eq!((capped.scanned, capped.enqueued), (2_500, 2_500));
            let all =
                reconcile_embeddings(pool, &platform, missing_only(10_000), stale_claim_seconds())
                    .await?;
            assert_eq!(
                (all.scanned, all.enqueued),
                (2_000, 2_000),
                "the heads the capped pass left, and none it took"
            );
            let (jobs, entities): (i64, i64) = sqlx::query_as(
                "SELECT count(*), count(DISTINCT entity_id)
                   FROM proxiima_core.embedding_jobs",
            )
            .fetch_one(pool)
            .await?;
            assert_eq!((jobs, entities), (4_500, 4_500));
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// With no owner, age or schema filters and a dense range of uncovered
    /// heads, reconcile seeks to the cursor and reads a page-sized range.
    /// See `Proxiima.Embeddings.reconcilePageSize`.
    #[tokio::test]
    async fn a_reconcile_step_reads_one_page_of_heads() -> Result<(), Box<dyn std::error::Error>> {
        const PAGE: i64 = proxiima_core::ledger!(Proxiima.Embeddings.reconcilePageSize);
        let (pg, db_name) = fresh_pg("proxiima_spg_embed").await;
        let _platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owner = owner_fixture();
            seed_uncovered_heads(pool, &owner, 20_000).await?;
            sqlx::query("VACUUM (ANALYZE) proxiima_core.memory")
                .execute(pool)
                .await?;
            sqlx::query("VACUUM (ANALYZE) proxiima_core.memory_head")
                .execute(pool)
                .await?;
            let cursor: Uuid = sqlx::query_scalar(
                "SELECT t FROM proxiima_core.memory ORDER BY t OFFSET 10000 LIMIT 1",
            )
            .fetch_one(pool)
            .await?;

            let mut tx = pool.begin().await?;
            let mut explain = proxiima_core::SqlText::new("EXPLAIN (ANALYZE, FORMAT JSON) ");
            explain.push(super::super::reconcile_embeddings_sql_for_tests());
            let plan: serde_json::Value = sqlx::query_scalar(explain)
                .bind(STUB_SPACE.model_id())
                .bind(1_000_000_i64)
                .bind("missing_only")
                .bind(None::<time::OffsetDateTime>)
                .bind(Vec::<String>::new())
                .bind(1024_i16)
                .bind(None::<Vec<Uuid>>)
                .bind(cursor)
                .bind(PAGE)
                .bind(vec![owner.into_inner()])
                .bind(None::<Vec<Uuid>>)
                .fetch_one(&mut *tx)
                .await?;
            tx.rollback().await?;
            let (memory_rows, memory_seq_scans) = memory_work(&plan);
            assert!(
                memory_rows <= 5_000.0,
                "the step read {memory_rows} rows of the memory tables, a page is 2,000; plan: {plan}"
            );
            assert_eq!(
                memory_seq_scans, 0,
                "the step scanned the table; plan: {plan}"
            );
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// A reconcile page over three named Owners, as the startup pass runs it:
    /// each Owner's range from its own start (`$11`), or from the age `Since`
    /// names, merged in key order. The page holds the first `PAGE` keys of
    /// those ranges, across all three Owners, and reads at most `PAGE` keys of
    /// each range, a probe of each kept row for being forgotten and a lock of
    /// each candidate, under a custom plan and under a generic one. See
    /// `Proxiima.Embeddings.reconcilePageSize`.
    #[tokio::test]
    async fn a_reconcile_page_over_named_owners_reads_their_ranges_in_key_order()
    -> Result<(), Box<dyn std::error::Error>> {
        const PAGE: i64 = proxiima_core::ledger!(Proxiima.Embeddings.reconcilePageSize);
        let (pg, db_name) = fresh_pg("proxiima_spg_embed").await;
        let _platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owners = [
                owner_fixture(),
                OwnerId::new(Uuid::now_v7()),
                OwnerId::new(Uuid::now_v7()),
            ];
            // Key order: each Owner's first block, then each Owner's second.
            for count in [1_000, 5_000] {
                for owner in &owners {
                    seed_uncovered_heads(pool, owner, count).await?;
                }
            }
            sqlx::query("VACUUM (ANALYZE) proxiima_core.memory")
                .execute(pool)
                .await?;
            sqlx::query("VACUUM (ANALYZE) proxiima_core.memory_head")
                .execute(pool)
                .await?;
            let keys = |owner: OwnerId, offset: i64| {
                sqlx::query_scalar::<_, Uuid>(
                    "SELECT t FROM proxiima_core.memory WHERE owner_id = $1
                      ORDER BY t OFFSET $2 LIMIT 1",
                )
                .bind(owner.into_inner())
                .bind(offset)
                .fetch_one(pool)
            };
            // The second Owner resumes halfway through its first block, so
            // the page holds the first Owner's first block, the rest of the
            // second Owner's and the start of the third Owner's.
            let starts = [Uuid::nil(), keys(owners[1], 499).await?, Uuid::nil()];
            let since: time::OffsetDateTime = sqlx::query_scalar(
                "SELECT proxiima_core.memory_created_at($1)",
            )
            .bind(keys(owners[0], 600).await?)
            .fetch_one(pool)
            .await?;
            for since in [None, Some(since)] {
                let expected: Vec<Uuid> = sqlx::query_scalar(
                    "SELECT m.t
                       FROM proxiima_core.memory m
                       JOIN unnest($1::uuid[], $2::uuid[]) AS s(owner_id, after)
                         ON m.owner_id = s.owner_id AND m.t > s.after
                      WHERE $3::timestamptz IS NULL
                         OR proxiima_core.memory_created_at(m.t) >= $3
                      ORDER BY m.t
                      LIMIT $4",
                )
                .bind(owners.map(OwnerId::into_inner).to_vec())
                .bind(starts.to_vec())
                .bind(since)
                .bind(PAGE)
                .fetch_all(pool)
                .await?;
                let page_owners: std::collections::BTreeSet<Uuid> = sqlx::query_scalar(
                    "SELECT owner_id FROM proxiima_core.memory WHERE t = ANY($1)",
                )
                .bind(&expected)
                .fetch_all(pool)
                .await?
                .into_iter()
                .collect();
                assert_eq!(page_owners.len(), 3, "the page crosses all three Owners");
                for generic in [false, true] {
                    let page = named_owner_page(pool, &owners, &starts, since, generic).await?;
                    assert_eq!(
                        page.jobs, expected,
                        "the page is the first {PAGE} keys of the ranges (since {since:?}, generic {generic})"
                    );
                    assert_eq!(
                        (page.examined, page.last),
                        (PAGE, expected.last().copied()),
                        "the page ends at the {PAGE}th key"
                    );
                    let (memory_rows, memory_seq_scans) = memory_work(&page.plan);
                    let bound = f64::from(u32::try_from(
                        (owners.len() + 2) * usize::try_from(PAGE)?,
                    )?);
                    assert!(
                        memory_rows <= bound,
                        "the page read {memory_rows} rows of the memory tables, more than {bound} \
                         (since {since:?}, generic {generic}); plan: {}",
                        page.plan
                    );
                    assert_eq!(
                        memory_seq_scans, 0,
                        "the page scanned the table; plan: {}",
                        page.plan
                    );
                }
            }
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// What [`named_owner_page`] saw.
    struct NamedOwnerPage {
        plan: serde_json::Value,
        /// The jobs the page enqueued, in key order: every key it held.
        jobs: Vec<Uuid>,
        examined: i64,
        last: Option<Uuid>,
    }

    /// Run the reconcile statement once over `owners` from `starts` (from
    /// `since`, folded into the range bound as the pass folds it), as a
    /// prepared statement under `EXPLAIN ANALYZE`, with a generic plan when
    /// `generic`, then once more to read what the page returns; rolled back,
    /// on a connection of its own that closes after.
    async fn named_owner_page(
        pool: &sqlx::PgPool,
        owners: &[OwnerId],
        starts: &[Uuid],
        since: Option<time::OffsetDateTime>,
        generic: bool,
    ) -> Result<NamedOwnerPage, Box<dyn std::error::Error>> {
        use sqlx::{Acquire as _, Row as _};

        const PAGE: i64 = proxiima_core::ledger!(Proxiima.Embeddings.reconcilePageSize);
        let uuids = |sql: &mut proxiima_core::SqlText, keys: &mut dyn Iterator<Item = Uuid>| {
            sql.push("ARRAY[");
            for (i, key) in keys.enumerate() {
                sql.push(if i == 0 { "'" } else { ", '" })
                    .push_uuid(key)
                    .push("'");
            }
            sql.push("]::uuid[]");
        };
        // `EXECUTE` takes its arguments as literals: a utility statement
        // reads no bound parameter.
        let mut execute = proxiima_core::SqlText::new("EXECUTE reconcile_page(");
        execute
            .push_literal(STUB_SPACE.model_id())?
            .push(", 1000000, ");
        let after = if let Some(since) = since {
            execute
                .push("'since', TIMESTAMPTZ 'epoch' + ")
                .push_i64(i64::try_from(since.unix_timestamp_nanos() / 1_000_000)?)
                .push(" * INTERVAL '1 millisecond'");
            super::super::reconcile::since_floor(since)
        } else {
            execute.push("'missing_only', NULL");
            Uuid::nil()
        };
        execute.push(", '{}', 1024, ");
        uuids(&mut execute, &mut owners.iter().map(|o| o.into_inner()));
        execute
            .push(", '")
            .push_uuid(after)
            .push("', ")
            .push_i64(PAGE)
            .push(", NULL, ");
        uuids(&mut execute, &mut starts.iter().copied());
        execute.push(")");
        let mut explain = proxiima_core::SqlText::new("EXPLAIN (ANALYZE, FORMAT JSON) ");
        explain.push_text(&execute);
        let mut prepare = proxiima_core::SqlText::new(
            "PREPARE reconcile_page(text, bigint, text, timestamptz, text[], smallint, uuid[], \
             uuid, bigint, uuid[], uuid[]) AS ",
        );
        prepare.push(super::super::reconcile_embeddings_sql_for_tests());

        let mut conn = pool.acquire().await?.detach();
        let mut tx = conn.begin().await?;
        if generic {
            sqlx::query("SET LOCAL plan_cache_mode = force_generic_plan")
                .execute(&mut *tx)
                .await?;
        }
        sqlx::raw_sql(prepare).execute(&mut *tx).await?;
        let plan: serde_json::Value = sqlx::query_scalar(explain).fetch_one(&mut *tx).await?;
        let jobs: Vec<Uuid> = sqlx::query_scalar(
            "SELECT entity_id FROM proxiima_core.embedding_jobs ORDER BY entity_id",
        )
        .fetch_all(&mut *tx)
        .await?;
        let returned = sqlx::query(execute).fetch_one(&mut *tx).await?;
        let page = NamedOwnerPage {
            plan,
            jobs,
            examined: returned.try_get("examined")?,
            last: returned.try_get("last_examined")?,
        };
        tx.rollback().await?;
        Ok(page)
    }

    /// `since_floor` bounds a range at the keys created at or after `since`,
    /// as `memory_created_at` reads a key's millisecond.
    #[test]
    fn since_floor_admits_the_keys_created_at_or_after_since() {
        let millis: u64 = 1_750_000_000_123;
        let key = Uuid::new_v7(uuid::Timestamp::from_unix(
            uuid::NoContext,
            millis / 1_000,
            u32::try_from(millis % 1_000).expect("millis") * 1_000_000,
        ));
        let at = |nanos: i128| time::OffsetDateTime::from_unix_timestamp_nanos(nanos).expect("at");
        let key_nanos = i128::from(millis) * 1_000_000;
        let floor = super::super::reconcile::since_floor;
        assert!(floor(at(key_nanos - 1)) < key, "created after since");
        assert!(floor(at(key_nanos)) < key, "created in since's millisecond");
        assert!(
            floor(at(key_nanos + 1)) > key,
            "created before since, in its millisecond"
        );
        assert_eq!(floor(at(-1)), Uuid::nil(), "before every key");
    }

    /// One startup-style pass over `owner` with `limit`, sharing `cursor`
    /// and recording its backends in `unsettled`.
    async fn sweep(
        pool: &sqlx::PgPool,
        platform: &crate::PgPlatformScope,
        owner: OwnerId,
        limit: i64,
        cursor: &proxiima_core::storage_ports::ReconcileCursor,
        unsettled: &proxiima_core::storage_ports::UnsettledBackends,
    ) -> Result<proxiima_core::ReconcileUntilOutcome, StorageError> {
        let owners = [owner];
        let (_stop_tx, stop) = proxiima_core::storage_ports::ReconcileStop::channel();
        super::super::reconcile_embeddings_with_platform_until(
            pool,
            platform,
            EmbeddingReconcileOptions {
                owners: Some(&owners),
                ..missing_only(limit)
            },
            stale_claim_seconds(),
            &stop.with_unsettled(unsettled.clone()),
            cursor,
        )
        .await
    }

    fn settled(scanned: u64, enqueued: u64) -> proxiima_core::ReconcileUntilOutcome {
        proxiima_core::ReconcileUntilOutcome::Settled(proxiima_core::EmbeddingReconcileOutcome {
            scanned,
            enqueued,
            skipped: scanned - enqueued,
        })
    }

    /// Remove every job, as if the drain had taken them, and answer their
    /// heads.
    async fn take_jobs(
        pool: &sqlx::PgPool,
    ) -> Result<std::collections::BTreeSet<Uuid>, sqlx::Error> {
        Ok(sqlx::query_scalar::<_, Uuid>(
            "DELETE FROM proxiima_core.embedding_jobs RETURNING entity_id",
        )
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect())
    }

    /// Passes sharing a cursor, each with a budget of one page, enqueue
    /// different heads: the second resumes after the first page. Each pass's
    /// jobs are removed after it, so its heads are missing again and only
    /// the cursor keeps the next pass off them. The sweep that reached the
    /// end starts again at the first memory, so the third pass reaches the
    /// first page's heads again. Every transaction settles, so no backend is
    /// left to end. See `Proxiima.Embeddings.reconcilePageSize`.
    #[tokio::test]
    async fn passes_resume_after_the_page_the_last_one_read_and_wrap_at_the_end()
    -> Result<(), Box<dyn std::error::Error>> {
        const PAGE: i64 = proxiima_core::ledger!(Proxiima.Embeddings.reconcilePageSize);
        let (pg, db_name) = fresh_pg("proxiima_spg_reconcile_resume").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owner = owner_fixture();
            seed_uncovered_heads(pool, &owner, 2 * i32::try_from(PAGE)?).await?;
            let cursor = proxiima_core::storage_ports::ReconcileCursor::default();
            let unsettled = proxiima_core::storage_ports::UnsettledBackends::default();
            let mut passes = Vec::new();
            for _ in 0..3 {
                let outcome = sweep(pool, &platform, owner, PAGE, &cursor, &unsettled).await?;
                assert_eq!(outcome, settled(2_000, 2_000));
                assert_eq!(unsettled.pending(), []);
                passes.push(take_jobs(pool).await?);
            }
            assert!(
                passes[0].is_disjoint(&passes[1]),
                "the second pass enqueued heads the first one had"
            );
            assert_eq!(passes[2], passes[0], "the third pass wrapped to the start");
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// A job on the first page that turns `failed` after the sweep passed it
    /// is enqueued again once the sweep wraps: the cursor gives every memory
    /// a turn, not every change one sweep.
    #[tokio::test]
    async fn a_job_that_fails_behind_the_cursor_is_enqueued_after_the_wrap()
    -> Result<(), Box<dyn std::error::Error>> {
        const PAGE: i64 = proxiima_core::ledger!(Proxiima.Embeddings.reconcilePageSize);
        let (pg, db_name) = fresh_pg("proxiima_spg_reconcile_wrap").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owner = owner_fixture();
            seed_uncovered_heads(pool, &owner, 2 * i32::try_from(PAGE)?).await?;
            let cursor = proxiima_core::storage_ports::ReconcileCursor::default();
            let unsettled = proxiima_core::storage_ports::UnsettledBackends::default();
            assert_eq!(
                sweep(pool, &platform, owner, PAGE, &cursor, &unsettled).await?,
                settled(2_000, 2_000)
            );
            let failed: Uuid = sqlx::query_scalar(
                "UPDATE proxiima_core.embedding_jobs
                    SET status = 'failed', last_error = 'provider down'
                  WHERE entity_id = (SELECT entity_id FROM proxiima_core.embedding_jobs
                                      ORDER BY entity_id LIMIT 1)
              RETURNING entity_id",
            )
            .fetch_one(pool)
            .await?;
            assert_eq!(
                sweep(pool, &platform, owner, 2 * PAGE, &cursor, &unsettled).await?,
                settled(2_001, 2_001),
                "the second page, then the failed job after the wrap"
            );
            let status: String = sqlx::query_scalar(
                "SELECT status::text FROM proxiima_core.embedding_jobs WHERE entity_id = $1",
            )
            .bind(failed)
            .fetch_one(pool)
            .await?;
            assert_eq!(status, "pending");
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// A candidate the first page skips (it moved to another Owner while
    /// the page waited on its lock) holds the cursor before it, though the
    /// second page succeeds, so the next pass reaches it once it is back.
    #[tokio::test]
    async fn a_skipped_candidate_holds_the_cursor_before_it()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::time::Duration;

        const PAGE: i64 = proxiima_core::ledger!(Proxiima.Embeddings.reconcilePageSize);
        let (pg, db_name) = fresh_pg("proxiima_spg_reconcile_skip").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> =
            async {
                let pool = pg.pool_for_tests();
                let owner = owner_fixture();
                let other = OwnerId::new(Uuid::now_v7());
                crate::test_fixtures::create_user(pool, other.as_user()).await?;
                seed_uncovered_heads(pool, &owner, 2 * i32::try_from(PAGE)?).await?;
                let keys: Vec<Uuid> = sqlx::query_scalar(
                    "SELECT t FROM proxiima_core.memory WHERE owner_id = $1 ORDER BY t LIMIT 1001",
                )
                .bind(owner.into_inner())
                .fetch_all(pool)
                .await?;
                let (before, skipped) = (keys[999], keys[1_000]);
                let move_to = |to: OwnerId| {
                    sqlx::query("UPDATE proxiima_core.memory SET owner_id = $2 WHERE t = $1")
                        .bind(skipped)
                        .bind(to.into_inner())
                };

                let mut transfer = pool.begin().await?;
                move_to(other).execute(transfer.as_mut()).await?;
                let cursor = Arc::new(proxiima_core::storage_ports::ReconcileCursor::default());
                let unsettled = proxiima_core::storage_ports::UnsettledBackends::default();
                let pass = tokio::spawn({
                    let (pool, platform) = (pool.clone(), platform.clone());
                    let (cursor, unsettled) = (Arc::clone(&cursor), unsettled.clone());
                    async move {
                        sweep(&pool, &platform, owner, 2 * PAGE - 1, &cursor, &unsettled).await
                    }
                });
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        let waiting: i64 = sqlx::query_scalar(
                            "SELECT count(*)::bigint
                           FROM pg_stat_activity
                          WHERE datname = current_database()
                            AND wait_event_type = 'Lock'
                            AND query LIKE '%WITH RECURSIVE named AS%'",
                        )
                        .fetch_one(pool)
                        .await
                        .unwrap_or(0);
                        if waiting > 0 {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("the page waits on the moving memory's lock");
                transfer.commit().await?;
                assert_eq!(
                    pass.await??,
                    settled(3_999, 3_999),
                    "every other candidate of both pages"
                );
                assert_eq!(
                    cursor.after(&owner, &STUB_SPACE, EmbeddingReconcileScope::MissingOnly),
                    Some(before),
                    "the cursor stops before the skipped candidate"
                );

                move_to(owner).execute(pool).await?;
                assert_eq!(
                    sweep(pool, &platform, owner, PAGE, &cursor, &unsettled).await?,
                    settled(1, 1)
                );
                let job: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM proxiima_core.embedding_jobs
                  WHERE owner_id = $1 AND entity_id = $2",
                )
                .bind(owner.into_inner())
                .bind(skipped)
                .fetch_one(pool)
                .await?;
                assert_eq!(job, 1, "the next pass reached the skipped candidate");
                Ok(())
            }
            .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// The rows a plan read of the memory tables (kept or filtered away, over
    /// every loop) and its sequential scans of them.
    fn memory_work(plan: &serde_json::Value) -> (f64, usize) {
        let mut rows = 0.0;
        let mut seq_scans = 0;
        let mut stack = vec![plan];
        while let Some(value) = stack.pop() {
            match value {
                serde_json::Value::Array(items) => stack.extend(items),
                serde_json::Value::Object(node) => {
                    if node
                        .get("Relation Name")
                        .and_then(serde_json::Value::as_str)
                        == Some("memory")
                    {
                        let metric = |key: &str| {
                            node.get(key)
                                .and_then(serde_json::Value::as_f64)
                                .unwrap_or_default()
                        };
                        rows += (metric("Actual Rows") + metric("Rows Removed by Filter"))
                            * metric("Actual Loops").max(1.0);
                        if node.get("Node Type").and_then(serde_json::Value::as_str)
                            == Some("Seq Scan")
                        {
                            seq_scans += 1;
                        }
                    }
                    stack.extend(node.values());
                }
                _ => {}
            }
        }
        (rows, seq_scans)
    }

    #[tokio::test]
    async fn insert_memory_embedding_noops_after_source_memory_deleted()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_embed").await;
        let _platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let owner = owner_fixture();
            let permit = owner_fact_write_permit(&owner).await?;
            let outcome = pg
                .ingest_fact_atomic(
                    &permit,
                    &fact_draft("deleted before embedding write"),
                    Some("stub-fact-embed"),
                )
                .await?;
            let claims = claim_pending_embedding_jobs(pg.pool_for_tests(), 1, &[], &[]).await?;
            assert_eq!(claims.len(), 1);
            assert_eq!(claimed_memory(&claims[0]), outcome.memory_id);
            assert_eq!(
                load_embedding_text(
                    pg.pool_for_tests(),
                    &owner,
                    fact(outcome.memory_id),
                    &[],
                    &core_embed_units(),
                )
                .await?,
                None,
            );

            sqlx::query(
                "DELETE FROM proxiima_core.embedding_jobs
                  WHERE entity_id = $1",
            )
            .bind(outcome.memory_id.into_inner())
            .execute(pg.pool_for_tests())
            .await?;
            sqlx::query("DELETE FROM proxiima_core.memory WHERE t = $1")
                .bind(outcome.memory_id.into_inner())
                .execute(pg.pool_for_tests())
                .await?;

            let embedding = vec![0.125; EMBEDDING_DIM];
            let mut tx = pg.pool_for_tests().begin().await?;
            insert_memory_embedding(
                &mut tx,
                &owner,
                MemoryKind::Fact,
                outcome.memory_id,
                &[stub_vector(embedding.clone())],
            )
            .await?;
            tx.commit().await?;

            assert_eq!(
                load_embedding_text(
                    pg.pool_for_tests(),
                    &owner,
                    fact(outcome.memory_id),
                    &[],
                    &core_embed_units(),
                )
                .await?,
                None,
            );
            assert_eq!(
                count_fact_embeddings(pg.pool_for_tests(), outcome.memory_id).await?,
                0
            );
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    async fn forget_by_hand(pool: &sqlx::PgPool, memory_id: MemoryId) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE proxiima_core.memory SET forgotten_at = now() WHERE t = $1")
            .bind(memory_id.into_inner())
            .execute(pool)
            .await
            .map(|_| ())
    }

    /// #488 S6: a job claimed before its memory is forgotten writes nothing.
    /// The claim commits first (the barrier is the claim's own transaction),
    /// then the flag commits, then the drainer's write arrives.
    #[tokio::test]
    async fn a_claimed_job_writes_no_vector_once_its_memory_is_forgotten()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_embed").await;
        let _platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let owner = owner_fixture();
            let permit = owner_fact_write_permit(&owner).await?;
            let memory = pg
                .ingest_fact_atomic(
                    &permit,
                    &fact_draft("forgotten mid-job"),
                    Some("stub-fact-embed"),
                )
                .await?;
            let claims = claim_pending_embedding_jobs(pg.pool_for_tests(), 1, &[], &[]).await?;
            assert_eq!(claims.len(), 1);
            assert_eq!(claimed_memory(&claims[0]), memory.memory_id);
            forget_by_hand(pg.pool_for_tests(), memory.memory_id).await?;
            let entity = EmbeddableEntityRef::Memory {
                kind: MemoryKind::Fact,
                memory_id: memory.memory_id,
            };
            let written = pg
                .insert_embedding(
                    &owner,
                    entity,
                    &[stub_vector(padded_embedding([0.4, 0.5, 0.6]))],
                    None,
                    EmbeddingWriteProof::for_claim_for_tests(&claims[0]),
                )
                .await?;
            assert_eq!(written.embedding_version, 0, "the write is refused");
            assert_eq!(
                count_fact_embeddings(pg.pool_for_tests(), memory.memory_id).await?,
                0
            );
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    fn claimed_writes<'a>(
        claims: &'a [proxiima_core::EmbeddingJobClaim],
        vectors: &'a [SpaceVector],
    ) -> Vec<EmbeddingWrite<'a>> {
        claims
            .iter()
            .map(|claim| EmbeddingWrite {
                owner: &claim.owner,
                entity: claim.entity,
                vectors,
                route_revision: None,
                proof: EmbeddingWriteProof::for_claim_for_tests(claim),
            })
            .collect()
    }

    /// A batch of claimed writes is one transaction: every vector lands and
    /// every claim completes, or a stale claim among them stops the batch
    /// before anything is written.
    #[tokio::test]
    async fn a_batch_write_lands_with_its_claims_or_not_at_all()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_embed").await;
        let _platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let owner = owner_fixture();
            let permit = owner_fact_write_permit(&owner).await?;
            for note in ["batch one", "batch two", "batch three"] {
                pg.ingest_fact_atomic(&permit, &fact_draft(note), Some("stub-fact-embed"))
                    .await?;
            }
            let pool = pg.pool_for_tests();
            let claims = claim_pending_embedding_jobs(pool, 3, &[], &[]).await?;
            assert_eq!(claims.len(), 3);
            let vectors = [stub_vector(padded_embedding([0.1, 0.2, 0.3]))];
            // The last claim lost its job to another drainer.
            let mut stale = claims.clone();
            stale[2].claim_token = Uuid::now_v7();
            let refused = pg
                .insert_embeddings(&claimed_writes(&stale, &vectors))
                .await;
            assert!(
                matches!(refused, Err(StorageError::Conflict(_))),
                "a stale claim stops the batch: {refused:?}"
            );
            let vectors_written: i64 =
                sqlx::query_scalar("SELECT count(*)::bigint FROM proxiima_core.embeddings")
                    .fetch_one(pool)
                    .await?;
            assert_eq!(vectors_written, 0, "nothing of the batch was written");
            let processing: i64 = sqlx::query_scalar(
                "SELECT count(*)::bigint FROM proxiima_core.embedding_jobs
                  WHERE status = 'processing'",
            )
            .fetch_one(pool)
            .await?;
            assert_eq!(processing, 3, "no claim of the batch was completed");

            let outcomes = pg
                .insert_embeddings(&claimed_writes(&claims, &vectors))
                .await?;
            assert_eq!(
                outcomes
                    .iter()
                    .map(|outcome| outcome.embedding_version)
                    .collect::<Vec<_>>(),
                [1, 1, 1]
            );
            let (vectors_written, jobs_left): (i64, i64) = sqlx::query_as(
                "SELECT (SELECT count(*) FROM proxiima_core.embeddings),
                        (SELECT count(*) FROM proxiima_core.embedding_jobs)",
            )
            .fetch_one(pool)
            .await?;
            assert_eq!((vectors_written, jobs_left), (3, 0));
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// Every write of a batch keeps its own vectors, in text order, its own
    /// space and its own next version; a forgotten memory among them writes
    /// nothing and answers version 0.
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn a_batch_writes_each_memory_its_own_vectors_and_none_for_a_forgotten_one()
    -> Result<(), Box<dyn std::error::Error>> {
        type Stored = Vec<(Uuid, String, i32, i32, f32)>;
        fn head<'a>(
            owner: &'a OwnerId,
            memory_id: MemoryId,
            vectors: &'a [SpaceVector],
        ) -> EmbeddingHeadWrite<'a> {
            EmbeddingHeadWrite {
                owner,
                entity: EmbeddableEntityRef::Memory {
                    kind: MemoryKind::Fact,
                    memory_id,
                },
                vectors,
            }
        }
        let (pg, db_name) = fresh_pg("proxiima_spg_embed").await;
        let _platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let owner = owner_fixture();
            let permit = owner_fact_write_permit(&owner).await?;
            let mut memories = Vec::new();
            for note in ["two chunks", "forgotten", "another model"] {
                memories.push(
                    pg.ingest_fact_atomic(&permit, &fact_draft(note), None)
                        .await?
                        .memory_id,
                );
            }
            proxiima_core::storage_ports::MemoryAuthoringPort::forget_memory(
                &pg,
                &permit,
                memories[1],
            )
            .await?;
            let pool = pg.pool_for_tests();

            let other_space = EmbeddingSpace::new("another-model", EmbeddingDim::D1024);
            let marked = |space: &EmbeddingSpace, mark: f32| {
                SpaceVector::new(space.clone(), padded_embedding([mark, 1.0, 0.0]))
                    .expect("1024-wide test vector")
            };
            let chunks = [marked(&STUB_SPACE, 1.0), marked(&STUB_SPACE, 2.0)];
            let hidden = [marked(&STUB_SPACE, 3.0)];
            let elsewhere = [marked(&other_space, 4.0)];
            let versions = |written: Vec<proxiima_core::EmbeddingWriteOutcome>| {
                written
                    .iter()
                    .map(|outcome| outcome.embedding_version)
                    .collect::<Vec<_>>()
            };
            let mut tx = pool.begin().await?;
            let first = insert_embeddings(
                &mut tx,
                &[
                    head(&owner, memories[0], &chunks),
                    head(&owner, memories[1], &hidden),
                    head(&owner, memories[2], &elsewhere),
                ],
            )
            .await?;
            assert_eq!(versions(first), [1, 0, 1]);
            let again = insert_embeddings(
                &mut tx,
                &[
                    head(&owner, memories[2], &hidden),
                    head(&owner, memories[0], &hidden),
                ],
            )
            .await?;
            assert_eq!(versions(again), [1, 2]);
            tx.commit().await?;

            let [two_chunks, _, other_model] = [0, 1, 2].map(|at| memories[at].into_inner());
            let stub = STUB_SPACE.model_id().to_owned();
            let other = other_space.model_id().to_owned();
            let stored: Stored = sqlx::query_as(
                "SELECT entity_id, model_id, embedding_version, chunk_ordinal, (vec::real[])[1]
                   FROM proxiima_core.embeddings ORDER BY (vec::real[])[1], entity_id",
            )
            .fetch_all(pool)
            .await?;
            assert_eq!(
                stored,
                [
                    // Its first version went when the head moved on.
                    (two_chunks, stub.clone(), 2, 0, 3.0),
                    (other_model, stub.clone(), 1, 0, 3.0),
                    (other_model, other.clone(), 1, 0, 4.0),
                ]
            );
            let heads: Vec<(Uuid, String, i32)> = sqlx::query_as(
                "SELECT entity_id, model_id, embedding_version
                   FROM proxiima_core.embedding_heads ORDER BY entity_id, model_id COLLATE \"C\"",
            )
            .fetch_all(pool)
            .await?;
            let mut expected = vec![
                (two_chunks, stub.clone(), 2),
                (other_model, other, 1),
                (other_model, stub, 1),
            ];
            expected.sort();
            assert_eq!(heads, expected);
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// The claim answers in queue order, whatever plan the UPDATE runs under: the
    /// newest memory first, also where a new model queues the older ones after it,
    /// and of one memory the job of the space that was queued first. The rows lie
    /// against the queue in the heap, and the join is forced off its nested loop,
    /// which makes the planner return heap order unless the statement orders its
    /// result.
    #[tokio::test]
    async fn claims_come_back_in_queue_order_whatever_the_plan()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_embed").await;
        let _platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let owner = owner_fixture();
            let permit = owner_fact_write_permit(&owner).await?;
            let mut notes = Vec::new();
            for note in ["written first", "written second", "written third"] {
                let written = pg
                    .ingest_fact_atomic(&permit, &fact_draft(note), Some("current"))
                    .await?;
                notes.push(written.memory_id.into_inner());
            }
            for note in notes.iter().rev() {
                crate::test_fixtures::enqueue_embedding_job(&pg, owner, *note, "next").await?;
            }
            let pool = pg.pool_for_tests();
            sqlx::raw_sql("ANALYZE proxiima_core.embedding_jobs")
                .execute(pool)
                .await?;
            let mut connection = pool.acquire().await?;
            sqlx::raw_sql("SET enable_nestloop = off")
                .execute(&mut *connection)
                .await?;
            // One alone shows which job is chosen, the rest how they are answered.
            let mut claims = claim_pending_embedding_jobs(&mut *connection, 1, &[], &[]).await?;
            claims.extend(claim_pending_embedding_jobs(&mut *connection, 5, &[], &[]).await?);
            let claimed = claims
                .iter()
                .map(|claim| (claimed_memory(claim).into_inner(), claim.space.model_id()));
            let newest_first = notes.iter().rev();
            let expected = newest_first.flat_map(|note| [(*note, "current"), (*note, "next")]);
            assert_eq!(claimed.collect::<Vec<_>>(), expected.collect::<Vec<_>>());
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// #488 S6: the drain does not claim a forgotten memory's pending job.
    #[tokio::test]
    async fn the_drain_does_not_claim_a_forgotten_memorys_job()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_embed").await;
        let _platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let owner = owner_fixture();
            let permit = owner_fact_write_permit(&owner).await?;
            let memory = pg
                .ingest_fact_atomic(
                    &permit,
                    &fact_draft("forgotten before claim"),
                    Some("stub-fact-embed"),
                )
                .await?;
            forget_by_hand(pg.pool_for_tests(), memory.memory_id).await?;
            assert!(
                claim_pending_embedding_jobs(pg.pool_for_tests(), 1, &[], &[])
                    .await?
                    .is_empty()
            );
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// A forget takes its memory's pending job out of the queue in its own
    /// transaction, so a forgotten head of the queue holds back no claim: the
    /// next claim takes the next live job.
    #[tokio::test]
    async fn a_forget_takes_its_pending_job_out_of_the_queue()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_embed").await;
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let owner = owner_fixture();
            let permit = owner_fact_write_permit(&owner).await?;
            let mut queued = Vec::new();
            for note in ["written first", "written second, then forgotten"] {
                let written = pg
                    .ingest_fact_atomic(&permit, &fact_draft(note), Some("stub-fact-embed"))
                    .await?;
                queued.push(written.memory_id);
            }
            let pool = pg.pool_for_tests();
            let jobs_of = |memory: MemoryId| {
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM proxiima_core.embedding_jobs WHERE entity_id = $1",
                )
                .bind(memory.into_inner())
            };
            let mut forget_tx = pool.begin().await?;
            forget_memory(
                &mut forget_tx,
                &crate::core_pg_sidecars(),
                &proxiima_core::owner_inverse::OwnerSurfaces::for_registry(
                    &proxiima_core::SpiiceRegistry::new().freeze_or_panic_for_tests(),
                ),
                queued[1].into_inner(),
                owner.into_inner(),
            )
            .await?;
            assert_eq!(jobs_of(queued[1]).fetch_one(forget_tx.as_mut()).await?, 0);
            forget_tx.commit().await?;

            let claims = claim_pending_embedding_jobs(pool, 1, &[], &[]).await?;
            assert_eq!(
                claims.iter().map(claimed_memory).collect::<Vec<_>>(),
                [queued[0]]
            );
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// A provider that rejects an input will reject it again. Requeueing such a
    /// job spins claim → reject → requeue forever, which is why the two failure
    /// causes need separate statuses.
    #[tokio::test]
    async fn permanently_failed_job_is_never_requeued() -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_embed").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let owner = owner_fixture();
            let permit = owner_fact_write_permit(&owner).await?;
            let outcome = pg
                .ingest_fact_atomic(
                    &permit,
                    &fact_draft("rejected forever"),
                    Some("stub-fact-embed"),
                )
                .await?;
            let pool = pg.pool_for_tests();
            let entity_id = outcome.memory_id.into_inner();

            let claims = claim_pending_embedding_jobs(pool, 1, &[], &[]).await?;
            assert_eq!(claims.len(), 1);
            let (status, _, claim_unstamped) = job_state(pool, entity_id).await?;
            assert_eq!(status, "processing");
            assert!(!claim_unstamped, "the claim must stamp claimed_at");
            assert_eq!(
                job_claim_token(pool, entity_id).await?,
                Some(claims[0].claim_token)
            );

            fail_embedding_job_permanently(
                pool,
                &platform,
                &claims[0],
                None,
                "embed text: over token limit",
            )
            .await?;
            assert_eq!(
                job_state(pool, entity_id).await?,
                (
                    "failed_permanent".to_owned(),
                    Some("embed text: over token limit".to_owned()),
                    true
                ),
            );

            let outcome =
                reconcile_embeddings(pool, &platform, missing_only(100), stale_claim_seconds())
                    .await?;
            assert_eq!(outcome.enqueued, 0, "a permanent rejection is not requeued");
            assert_eq!(job_state(pool, entity_id).await?.0, "failed_permanent");

            // The terminal backlog is still visible to an operator.
            assert_eq!(count_embedding_job_status(pool, &owner).await?.failed, 1);
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// The backlog read alone answers what the full observability read
    /// reports, with jobs in every status.
    #[tokio::test]
    async fn the_job_backlog_read_matches_the_observability_backlog()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_embed").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let owner = owner_fixture();
            let permit = owner_fact_write_permit(&owner).await?;
            for note in ["one", "two", "three", "four"] {
                pg.ingest_fact_atomic(&permit, &fact_draft(note), Some("stub-fact-embed"))
                    .await?;
            }
            let pool = pg.pool_for_tests();
            let claims = claim_pending_embedding_jobs(pool, 3, &[], &[]).await?;
            assert_eq!(claims.len(), 3);
            fail_embedding_job_permanently(pool, &platform, &claims[0], None, "rejected forever")
                .await?;
            fail_embedding_job(pool, &claims[1], "transient").await?;

            let backlog = pg.embedding_job_backlog().await?;
            assert_eq!(backlog, local_observability(&platform).await?.backlog);
            assert!(
                backlog.pending > 0 && backlog.processing > 0 && backlog.failed > 0,
                "every status holds a job: {backlog:?}"
            );
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    #[tokio::test]
    async fn permanently_failed_earlier_candidate_does_not_starve_later_missing_one()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_embed").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let owner = owner_fixture();
            let permit = owner_fact_write_permit(&owner).await?;
            let permanently_rejected = pg
                .ingest_fact_atomic(
                    &permit,
                    &fact_draft("earlier permanent rejection"),
                    Some("stub-fact-embed"),
                )
                .await?;
            let later_missing = pg
                .ingest_fact_atomic(&permit, &fact_draft("later missing embedding"), None)
                .await?;
            let pool = pg.pool_for_tests();

            let claims = claim_pending_embedding_jobs(pool, 1, &[], &[]).await?;
            assert_eq!(claims.len(), 1);
            assert_eq!(claimed_memory(&claims[0]), permanently_rejected.memory_id);
            fail_embedding_job_permanently(
                pool,
                &platform,
                &claims[0],
                None,
                "provider rejects forever",
            )
            .await?;

            let reconciled = reconcile_embeddings(
                pool,
                &platform,
                EmbeddingReconcileOptions {
                    space: &STUB_SPACE,
                    owners: None,
                    scope: EmbeddingReconcileScope::MissingOnly,
                    limit: Some(1),
                    route_revision: None,
                    non_embeddable_schemas: &[],
                },
                stale_claim_seconds(),
            )
            .await?;
            assert_eq!(reconciled.scanned, 1);
            assert_eq!(reconciled.enqueued, 1);
            assert_eq!(
                job_state(pool, later_missing.memory_id.into_inner())
                    .await?
                    .0,
                "pending"
            );
            assert_eq!(
                job_state(pool, permanently_rejected.memory_id.into_inner())
                    .await?
                    .0,
                "failed_permanent"
            );
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    #[derive(Debug, PartialEq, Eq, sqlx::FromRow)]
    struct JobSnapshot {
        job_id: Uuid,
        owner_id: Uuid,
        retry_position: Option<Uuid>,
        status: String,
        last_error: Option<String>,
        claim_token: Option<Uuid>,
        unclaimed: bool,
    }

    #[derive(Debug)]
    struct BackfillProgress {
        enqueued: Vec<usize>,
        permanent_before: JobSnapshot,
        permanent_after: JobSnapshot,
        other_model_before: JobSnapshot,
        other_model_after: JobSnapshot,
        later_target_jobs: i64,
        foreign_owner_jobs: i64,
    }

    /// A permanent rejection must not consume every bounded owner backfill
    /// pass while a later, still-unqueued Fact needs the active model.
    #[tokio::test]
    async fn owner_backfill_skips_permanently_failed_jobs_before_its_limit()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_embed").await;
        let _platform = pg.platform_scope_for_host();
        let observed = observe_owner_backfill_progress(&pg).await;
        drop(pg);
        let cleanup = drop_db(&db_name).await;
        cleanup?;
        let observed = observed?;
        assert_eq!(observed.permanent_before, observed.permanent_after);
        assert_eq!(observed.permanent_after.status, "failed_permanent");
        assert_eq!(observed.other_model_before, observed.other_model_after);
        assert_eq!(observed.other_model_after.status, "pending");
        assert_eq!(observed.foreign_owner_jobs, 0);
        assert_eq!(
            observed.enqueued,
            [1, 0, 0],
            "an existing permanent failure must not hide the later missing job"
        );
        assert_eq!(observed.later_target_jobs, 1);
        Ok(())
    }

    async fn observe_owner_backfill_progress(
        pg: &crate::PgStorage,
    ) -> Result<BackfillProgress, Box<dyn std::error::Error>> {
        let owner = owner_fixture();
        let foreign_owner = OwnerId::from(proxiima_core::UserId::new(Uuid::now_v7()));
        let foreign = backfill_note(pg, &foreign_owner, "foreign earlier Fact", None).await?;
        let earlier = backfill_note(
            pg,
            &owner,
            "permanent earlier Fact",
            Some("stub-fact-embed"),
        )
        .await?;
        let pool = pg.pool_for_tests();
        let platform = pg.platform_scope_for_host();
        let claims = claim_pending_embedding_jobs(pool, 1, &[], &[]).await?;
        if claims.len() != 1 || claimed_memory(&claims[0]) != earlier {
            return Err("the real claim must target only the earlier Fact".into());
        }
        let later = backfill_note(
            pg,
            &owner,
            "later missing target model",
            Some("other-model"),
        )
        .await?;
        if foreign.into_inner() >= earlier.into_inner()
            || earlier.into_inner() >= later.into_inner()
        {
            return Err(
                "backfill fixture Facts must be ordered by their real admission IDs".into(),
            );
        }
        fail_embedding_job_permanently(
            pool,
            &platform,
            &claims[0],
            None,
            "provider rejects this input forever",
        )
        .await?;
        let permanent_before = job_snapshot(pool, earlier, "stub-fact-embed").await?;
        let other_model_before = job_snapshot(pool, later, "other-model").await?;
        let registry = SpiiceRegistry::new().freeze_or_panic_for_tests();
        let configured_pg = pg.clone().with_spiices(&registry);
        let engine =
            Engine::new_or_panic_for_tests(registry, Arc::new(configured_pg).storage_ports())
                .with_embedding_router(routed(RecordingBatchEmbedding {
                    batch_widths: Arc::default(),
                }));
        let user_id = owner.as_user();
        let authz = authenticated_context(AuthzContext::for_subject(user_id, AuthPath::HostBearer));
        let mut enqueued = Vec::new();
        for _ in 0..3 {
            enqueued.push(
                engine
                    .backfill_missing_embeddings(&authz, &owner, 1)
                    .await?,
            );
        }
        Ok(BackfillProgress {
            enqueued,
            permanent_before,
            permanent_after: job_snapshot(pool, earlier, "stub-fact-embed").await?,
            other_model_before,
            other_model_after: job_snapshot(pool, later, "other-model").await?,
            later_target_jobs: sqlx::query_scalar(
                "SELECT count(*) FROM proxiima_core.embedding_jobs
                  WHERE owner_id = $1 AND entity_id = $2 AND model_id = 'stub-fact-embed'",
            )
            .bind(owner.into_inner())
            .bind(later.into_inner())
            .fetch_one(pool)
            .await?,
            foreign_owner_jobs: count_jobs(pool, foreign.into_inner()).await?,
        })
    }

    async fn backfill_note(
        pg: &crate::PgStorage,
        owner: &OwnerId,
        text: &str,
        model: Option<&str>,
    ) -> Result<MemoryId, StorageError> {
        let mut draft = fact_draft(text);
        draft.schema_id = SchemaId::new("core/agent-note-v1".into());
        let spaces = proxiima_core::WriteSpaces::new(
            *owner,
            model
                .map(|model| EmbeddingSpace::new(model, EmbeddingDim::D1024))
                .into_iter()
                .collect(),
            None,
        );
        let written = ingest_note_fact(pg, owner, &draft, &spaces, text, text).await?;
        let loaded = load_embedding_text(
            pg.pool_for_tests(),
            owner,
            fact(written.memory_id),
            &[],
            &core_embed_units(),
        )
        .await?;
        if loaded.is_none_or(|text| text.is_empty()) {
            return Err(StorageError::Internal(
                "backfill fixture must have real embedding text".into(),
            ));
        }
        Ok(written.memory_id)
    }

    async fn job_snapshot(
        pool: &sqlx::PgPool,
        memory_id: MemoryId,
        model: &str,
    ) -> Result<JobSnapshot, sqlx::Error> {
        sqlx::query_as(
            "SELECT job_id, owner_id, retry_position, status::text, last_error, claim_token,
                    claimed_at IS NULL AS unclaimed
               FROM proxiima_core.embedding_jobs WHERE entity_id = $1 AND model_id = $2",
        )
        .bind(memory_id.into_inner())
        .bind(model)
        .fetch_one(pool)
        .await
    }

    #[tokio::test]
    async fn reconcile_cannot_recreate_job_after_concurrent_forget()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_embed").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let owner = owner_fixture();
            let permit = owner_fact_write_permit(&owner).await?;
            let written = pg
                .ingest_fact_atomic(&permit, &fact_draft("forget during reconcile"), None)
                .await?;
            let pool = pg.pool_for_tests();
            let t = written.memory_id.into_inner();

            let mut forget_tx = pool.begin().await?;
            sqlx::query("SELECT t FROM proxiima_core.memory WHERE t = $1 FOR UPDATE")
                .bind(t)
                .fetch_one(forget_tx.as_mut())
                .await?;

            let mut reconcile = {
                let pool = pool.clone();
                tokio::spawn(async move {
                    reconcile_embeddings(
                        &pool,
                        &platform,
                        EmbeddingReconcileOptions {
                            space: &STUB_SPACE,
                            owners: None,
                            scope: EmbeddingReconcileScope::MissingOnly,
                            limit: Some(10),
                            route_revision: None,
                            non_embeddable_schemas: &[],
                        },
                        stale_claim_seconds(),
                    )
                    .await
                })
            };
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(50), &mut reconcile)
                    .await
                    .is_err(),
                "reconcile must wait on the memory row selected for enqueue"
            );

            forget_memory(
                &mut forget_tx,
                &crate::core_pg_sidecars(),
                &proxiima_core::owner_inverse::OwnerSurfaces::for_registry(
                    &proxiima_core::SpiiceRegistry::new().freeze_or_panic_for_tests(),
                ),
                t,
                owner.into_inner(),
            )
            .await?;
            forget_tx.commit().await?;

            let reconciled = reconcile.await??;
            assert_eq!(reconciled.enqueued, 0);
            let jobs: i64 = sqlx::query_scalar(
                "SELECT count(*)::bigint
                   FROM proxiima_core.embedding_jobs
                  WHERE entity_id = $1",
            )
            .bind(t)
            .fetch_one(pool)
            .await?;
            assert_eq!(jobs, 0, "forget must not leave a recreated orphan job");
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    #[tokio::test]
    async fn claim_renewal_prevents_reclaim_without_changing_fence()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_embed").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let owner = owner_fixture();
            let permit = owner_fact_write_permit(&owner).await?;
            let written = pg
                .ingest_fact_atomic(
                    &permit,
                    &fact_draft("renewed live claim"),
                    Some("stub-fact-embed"),
                )
                .await?;
            let pool = pg.pool_for_tests();
            let claims = claim_pending_embedding_jobs(pool, 1, &[], &[]).await?;
            let claim = &claims[0];

            sqlx::query(
                "UPDATE proxiima_core.embedding_jobs
                    SET claimed_at = now() - make_interval(secs => $2::double precision)
                  WHERE entity_id = $1",
            )
            .bind(written.memory_id.into_inner())
            .bind(f64::from(u32::try_from(stale_claim_seconds())?) * 2.0)
            .execute(pool)
            .await?;

            assert_eq!(pg.renew_embedding_jobs(&claims).await?, 1);
            assert_eq!(
                job_claim_token(pool, written.memory_id.into_inner()).await?,
                Some(claim.claim_token),
                "heartbeat must retain the fencing token"
            );
            assert_eq!(
                local_observability(&platform).await?.stale_processing_jobs,
                0
            );
            assert_eq!(
                reclaim_stale_embedding_jobs(pool, stale_claim_seconds()).await?,
                0,
                "renewed live claim must not be reclaimed"
            );
            complete_embedding_job(pool, claim).await?;
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    // `Proxiima.Embeddings.settleClaim`.
    #[tokio::test]
    async fn reclaimed_claim_cannot_mutate_successor_job() -> Result<(), Box<dyn std::error::Error>>
    {
        let (pg, db_name) = fresh_pg("proxiima_spg_embed").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let owner = owner_fixture();
            let permit = owner_fact_write_permit(&owner).await?;
            let outcome = pg
                .ingest_fact_atomic(
                    &permit,
                    &fact_draft("fenced claim"),
                    Some("stub-fact-embed"),
                )
                .await?;
            let pool = pg.pool_for_tests();
            let old_claims = claim_pending_embedding_jobs(pool, 1, &[], &[]).await?;
            let old_claim = old_claims[0].clone();

            sqlx::query(
                "UPDATE proxiima_core.embedding_jobs
                    SET claimed_at = now() - make_interval(secs => $2::double precision)
                  WHERE entity_id = $1",
            )
            .bind(outcome.memory_id.into_inner())
            .bind(f64::from(u32::try_from(stale_claim_seconds())?) * 2.0)
            .execute(pool)
            .await?;
            assert_eq!(
                reclaim_stale_embedding_jobs(pool, stale_claim_seconds()).await?,
                1
            );

            let successor_claims = claim_pending_embedding_jobs(pool, 1, &[], &[]).await?;
            assert_eq!(successor_claims.len(), 1);
            let successor = &successor_claims[0];
            assert_eq!(old_claim.job_id, successor.job_id);
            assert_ne!(old_claim.claim_token, successor.claim_token);
            assert_eq!(
                job_claim_token(pool, outcome.memory_id.into_inner()).await?,
                Some(successor.claim_token)
            );
            assert_eq!(
                job_state(pool, outcome.memory_id.into_inner()).await?.0,
                "processing"
            );

            let stale_write = insert_claimed_fact_embedding(&pg, &old_claim, [0.1, 0.2, 0.3]).await;
            assert!(
                matches!(stale_write, Err(StorageError::Conflict(_))),
                "stale worker embedding write must be fenced: {stale_write:?}"
            );
            assert_eq!(count_fact_embeddings(pool, outcome.memory_id).await?, 0);

            assert_eq!(
                pg.renew_embedding_jobs(std::slice::from_ref(&old_claim))
                    .await?,
                0
            );
            for stale in [
                complete_embedding_job(pool, &old_claim).await,
                fail_embedding_job(pool, &old_claim, "stale failure").await,
                fail_embedding_job_permanently(pool, &platform, &old_claim, None, "stale").await,
                release_embedding_jobs(pool, std::slice::from_ref(&old_claim), "stale release")
                    .await,
            ] {
                assert!(
                    matches!(stale, Err(StorageError::Conflict(_))),
                    "stale worker transition must be fenced: {stale:?}"
                );
            }
            assert_eq!(
                job_state(pool, outcome.memory_id.into_inner()).await?.0,
                "processing"
            );
            assert_eq!(
                job_claim_token(pool, outcome.memory_id.into_inner()).await?,
                Some(successor.claim_token)
            );

            insert_claimed_fact_embedding(&pg, successor, [0.4, 0.5, 0.6]).await?;
            assert_eq!(count_fact_embeddings(pool, outcome.memory_id).await?, 1);
            assert_eq!(
                load_embedding_head_version(
                    pool,
                    EntityKind::Fact,
                    outcome.memory_id.into_inner(),
                    "stub-fact-embed",
                )
                .await?,
                Some(1)
            );
            let remaining: i64 = sqlx::query_scalar(
                "SELECT count(*)::bigint FROM proxiima_core.embedding_jobs WHERE entity_id = $1",
            )
            .bind(outcome.memory_id.into_inner())
            .fetch_one(pool)
            .await?;
            assert_eq!(remaining, 0, "the successor can finalize its own claim");
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    async fn assert_claim_fenced(
        pg: &crate::PgStorage,
        stale: &EmbeddingJobClaim,
    ) -> Result<(), StorageError> {
        let claims = std::slice::from_ref(stale);
        assert_eq!(pg.renew_embedding_jobs(claims).await?, 0);
        for transition in [
            pg.complete_embedding_job(stale).await,
            pg.fail_embedding_job(stale, "stale failure").await,
            pg.fail_embedding_job_permanently(stale, None, "stale refusal")
                .await,
            pg.release_embedding_jobs(claims, "stale release").await,
            pg.defer_embedding_jobs(claims, "stale deferral").await,
            insert_claimed_fact_embedding(pg, stale, [0.1, 0.2, 0.3])
                .await
                .map(|_| ()),
        ] {
            assert!(
                matches!(transition, Err(StorageError::Conflict(_))),
                "a former claim cannot change the job or publish a vector: {transition:?}"
            );
        }
        Ok(())
    }

    /// The completion of a batch locks its oldest memory's job first. The claims come
    /// newest first: a hand-back that locked in that order would wait for the
    /// completion while that waits for it. A renewal waits for nobody, nor does the
    /// recovery of old claims.
    #[tokio::test]
    async fn a_claimed_batch_is_locked_oldest_first() -> Result<(), Box<dyn std::error::Error>> {
        let (pg, _database) = fresh_pg("proxiima_spg_embed").await;
        let owner = owner_fixture();
        for text in ["older", "newer"] {
            queued_note(&pg, owner, text).await?;
        }
        let claims = pg.claim_pending_embedding_jobs(2, &[], &[]).await?;
        let [newer, older] = claims.as_slice() else {
            return Err("expected both notes".into());
        };
        let pool = pg.pool_for_tests();
        let lock = "SELECT 1 FROM proxiima_core.embedding_jobs WHERE job_id = $1 FOR UPDATE NOWAIT";
        let mut holder = pool.begin().await?;
        sqlx::query(lock)
            .bind(older.job_id)
            .execute(&mut *holder)
            .await?;
        assert_eq!(pg.renew_embedding_jobs(&claims).await?, 1, "the newer one");

        let takes_both = async {
            crate::test_fixtures::wait_for_lock_waiters(pool, 1).await;
            sqlx::query(lock)
                .bind(newer.job_id)
                .execute(&mut *holder)
                .await?;
            holder.commit().await
        };
        let handed_back = pg.defer_embedding_jobs(&claims, "bad gateway");
        let (handed_back, took_both) = tokio::join!(handed_back, takes_both);
        took_both?;
        handed_back?;

        let claims = pg.claim_pending_embedding_jobs(2, &[], &[]).await?;
        assert_eq!(claims.len(), 2);
        sqlx::query(
            "UPDATE proxiima_core.embedding_jobs SET claimed_at = now() - interval '1 hour'",
        )
        .execute(pool)
        .await?;
        let mut settles = pool.begin().await?;
        sqlx::query(lock)
            .bind(older.job_id)
            .execute(&mut *settles)
            .await?;
        assert_eq!(
            pg.reclaim_stale_embedding_jobs(60).await?,
            1,
            "the newer one"
        );
        settles.rollback().await?;
        assert_eq!(
            pg.reclaim_stale_embedding_jobs(60).await?,
            1,
            "the older one"
        );
        Ok(())
    }

    // `Proxiima.Embeddings.transferJob`.
    async fn assert_destination_can_claim_immediately(
        pg: &crate::PgStorage,
        stale: &EmbeddingJobClaim,
        destination: OwnerId,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let pool = pg.pool_for_tests();
        let job = job_snapshot(pool, claimed_memory(stale), stale.space.model_id()).await?;
        assert_eq!(job.owner_id, destination.into_inner());
        assert_eq!(job.job_id, stale.job_id);
        assert_eq!(job.status, "pending");
        assert!(job.unclaimed, "the move clears the claim time");
        assert_eq!(job.claim_token, None);
        assert_claim_fenced(pg, stale).await?;

        let claims = pg.claim_pending_embedding_jobs(1, &[], &[]).await?;
        assert_eq!(claims.len(), 1);
        let successor = &claims[0];
        assert_eq!(successor.job_id, stale.job_id);
        assert_eq!(successor.owner, destination);
        assert_ne!(successor.claim_token, stale.claim_token);
        assert_claim_fenced(pg, stale).await?;
        let former_owner = EmbeddingJobClaim {
            owner: stale.owner,
            ..successor.clone()
        };
        assert_claim_fenced(pg, &former_owner).await?;
        insert_claimed_fact_embedding(pg, successor, [0.4, 0.5, 0.6]).await?;
        assert_eq!(count_fact_embeddings(pool, claimed_memory(stale)).await?, 1);
        Ok(())
    }

    #[tokio::test]
    async fn source_claim_cannot_finalize_a_job_after_owner_transfer()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, _database) = fresh_pg("proxiima_spg_embed").await;
        let source = owner_fixture();
        let permit = owner_fact_write_permit(&source).await?;
        let written = pg
            .ingest_fact_atomic(
                &permit,
                &fact_draft("claim crosses transfer"),
                Some(STUB_SPACE.model_id()),
            )
            .await?;
        let claims = pg.claim_pending_embedding_jobs(1, &[], &[]).await?;
        let destination = OwnerId::from(GroupId::new(Uuid::now_v7()));
        let registry = SpiiceRegistry::new().freeze_or_panic_for_tests();
        let surfaces = proxiima_core::owner_inverse::OwnerSurfaces::for_registry(&registry);
        let mut wake = proxiima_core::write_wake::WriteWake::subscribe();
        assert!(
            pg.transfer_to_owner(
                &OwnerWritePermit::transfer_for_tests(source, MemoryKind::Fact, destination),
                EntityId::Memory(written.memory_id),
                destination,
                &surfaces,
                &proxiima_core::WriteSpaces::new(destination, vec![STUB_SPACE.clone()], None),
            )
            .await?,
            "the transfer moves the processing job with its Memory"
        );
        tokio::time::timeout(std::time::Duration::from_secs(1), wake.changed())
            .await
            .map_err(|_| "a committed transfer wakes the drains")?;
        assert_destination_can_claim_immediately(&pg, &claims[0], destination).await
    }

    #[tokio::test]
    async fn a_whole_group_move_ends_only_the_processing_claim()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, _database) = fresh_pg("proxiima_spg_group_move").await;
        let pool = pg.pool_for_tests();
        let group = GroupId::new(Uuid::now_v7());
        let source = OwnerId::from(group);
        let destination = owner_fixture();
        let user = destination.as_user();
        crate::test_fixtures::add_member(pool, group, user, proxiima_core::Relation::Admin).await?;
        let authz = authenticated_context(AuthzContext::for_subject_with_role(
            user,
            [(source, proxiima_core::Role::admin())],
            AuthPath::HostBearer,
        ));
        let engine = Engine::new_or_panic_for_tests(
            SpiiceRegistry::new().freeze_or_panic_for_tests(),
            Arc::new(pg.clone()).storage_ports(),
        )
        .with_embedding_router(routed(RecordingBatchEmbedding {
            batch_widths: Arc::default(),
        }));

        for text in ["failed", "refused", "retried"] {
            queued_note(&pg, source, text).await?;
        }
        let jobs = pg.claim_pending_embedding_jobs(3, &[], &[]).await?;
        let [failed, refused, retry] = jobs.as_slice() else {
            return Err("expected three queued notes".into());
        };
        pg.fail_embedding_job(failed, "transient").await?;
        pg.fail_embedding_job_permanently(refused, None, "refused")
            .await?;
        pg.defer_embedding_jobs(std::slice::from_ref(retry), "retry")
            .await?;
        let claims = pg.claim_pending_embedding_jobs(1, &[], &[]).await?;
        let stale = &claims[0];
        let retried = job_snapshot(pool, claimed_memory(stale), STUB_SPACE.model_id()).await?;
        assert!(retried.retry_position.is_some());
        let pending = MemoryId::new(queued_note(&pg, source, "pending").await?);
        let mut unchanged = Vec::new();
        for id in [claimed_memory(failed), claimed_memory(refused), pending] {
            let job = job_snapshot(pool, id, STUB_SPACE.model_id()).await?;
            unchanged.push((id, job));
        }

        let movement = engine.prepare_group_move(&authz, group).await?;
        let platform = pg.platform_scope_for_host();
        let mut rolled_back = platform.begin_group_move(&movement).await?;
        assert_eq!(rolled_back.move_whole_group().await?, 4);
        rolled_back.rollback().await?;
        assert_eq!(pg.renew_embedding_jobs(&claims).await?, 1);

        let mut moving = platform.begin_group_move(&movement).await?;
        assert_eq!(moving.move_whole_group().await?, 4);
        assert_eq!(
            pg.renew_embedding_jobs(&claims).await?,
            0,
            "the move holds the job"
        );
        moving.commit_with_holder_caps().await?;
        assert_eq!(
            pg.renew_embedding_jobs(&claims).await?,
            0,
            "the move ended the claim"
        );
        for (id, before) in unchanged {
            assert_eq!(
                job_snapshot(pool, id, STUB_SPACE.model_id()).await?,
                JobSnapshot {
                    owner_id: destination.into_inner(),
                    ..before
                }
            );
        }
        let moved = job_snapshot(pool, claimed_memory(stale), STUB_SPACE.model_id()).await?;
        assert_eq!(moved.retry_position, retried.retry_position);
        assert_eq!(moved.last_error, retried.last_error);
        // The job that never failed goes first, though it was queued later.
        let first = pg.claim_pending_embedding_jobs(1, &[], &[]).await?;
        assert_eq!(
            first.iter().map(claimed_memory).collect::<Vec<_>>(),
            [pending]
        );
        assert_destination_can_claim_immediately(&pg, stale, destination).await
    }

    #[tokio::test]
    async fn a_transfer_drops_a_claim_outside_the_destination_route()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, _database) = fresh_pg("proxiima_spg_transfer_route").await;
        let source = owner_fixture();
        let registry = SpiiceRegistry::new().freeze_or_panic_for_tests();
        let surfaces = proxiima_core::owner_inverse::OwnerSurfaces::for_registry(&registry);
        for space in [
            None,
            Some(EmbeddingSpace::new("other-model", EmbeddingDim::D1024)),
        ] {
            let destination = OwnerId::from(GroupId::new(Uuid::now_v7()));
            let id = queued_note(&pg, source, "leaving the source space").await?;
            let claims = pg.claim_pending_embedding_jobs(1, &[], &[]).await?;
            let stale = &claims[0];
            assert_eq!(claimed_memory(stale).into_inner(), id);
            let spaces =
                proxiima_core::WriteSpaces::new(destination, space.iter().cloned().collect(), None);
            assert!(
                pg.transfer_to_owner(
                    &OwnerWritePermit::transfer_for_tests(source, MemoryKind::Fact, destination),
                    EntityId::Memory(claimed_memory(stale)),
                    destination,
                    &surfaces,
                    &spaces,
                )
                .await?
            );
            assert_claim_fenced(&pg, stale).await?;
            let remaining = count_jobs(pg.pool_for_tests(), id).await?;
            if let Some(space) = space {
                assert_eq!(remaining, 1, "only the new space needs a job");
                let claims = pg.claim_pending_embedding_jobs(1, &[], &[]).await?;
                assert_eq!(claims.len(), 1);
                let fresh = &claims[0];
                assert_ne!(fresh.job_id, stale.job_id);
                assert_eq!(fresh.owner, destination);
                assert_eq!(claimed_memory(fresh), claimed_memory(stale));
                assert_eq!(fresh.space, space);
                assert_claim_fenced(&pg, stale).await?;
                insert_claimed_fact_embedding(&pg, fresh, [0.4, 0.5, 0.6]).await?;
            } else {
                assert_eq!(remaining, 0, "no space keeps the source job");
            }
        }
        Ok(())
    }

    /// Reconcile is the maintenance entry point, so it is what has to carry
    /// the reclaim: nothing else runs on the `maintain-embeddings` path.
    #[tokio::test]
    async fn reconcile_reclaims_an_abandoned_claim() -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_embed").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let owner = owner_fixture();
            let permit = owner_fact_write_permit(&owner).await?;
            let outcome = pg
                .ingest_fact_atomic(
                    &permit,
                    &fact_draft("abandoned by reconcile"),
                    Some("stub-fact-embed"),
                )
                .await?;
            let pool = pg.pool_for_tests();
            let entity_id = outcome.memory_id.into_inner();
            claim_pending_embedding_jobs(pool, 1, &[], &[]).await?;
            sqlx::query(
                "UPDATE proxiima_core.embedding_jobs
                    SET claimed_at = now() - make_interval(secs => $2::double precision)
                  WHERE entity_id = $1",
            )
            .bind(entity_id)
            .bind(f64::from(u32::try_from(stale_claim_seconds())?) * 2.0)
            .execute(pool)
            .await?;

            reconcile_embeddings(pool, &platform, missing_only(100), stale_claim_seconds()).await?;
            assert_eq!(job_state(pool, entity_id).await?.0, "pending");
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// A sidecar may key its memory on a column of its own naming, and the
    /// embedding drain still finds its text.
    ///
    /// The twin of the projection lane's renamed-key fixture. The drain is
    /// driven by `EmbeddingRecipe::resolve`, which binds a unit to its
    /// sidecar TABLE and never sees a `Surface`, so before
    /// `MemoryEmbedUnit::key_column` existed both statements here spelled
    /// the memory column `t`: a spiice that keyed its sidecar on anything
    /// else got no text, its job completed with nothing embedded, and the
    /// memory was semantically invisible with no error anywhere.
    ///
    /// The unit is hand-built rather than frozen from a contract for the
    /// reason the projection fixture states: reaching this statement from a
    /// registration would exercise the registry, and the statement is what
    /// is under test. Freeze's own refusal for a unit whose sidecar
    /// declares no memory key is `EmbeddedSidecarNotMemoryKeyed`.
    #[tokio::test]
    async fn the_drain_reads_text_through_the_declared_memory_key_column()
    -> Result<(), Box<dyn std::error::Error>> {
        const RENAMED_TABLE: &str = "proxiima_core.renamed_embed_note_v1";
        const RENAMED_KEY: &str = "note_memory_id";

        let (pg, db_name) = fresh_pg("proxiima_spg_embed_key").await;
        let _platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let owner = owner_fixture();
            let permit = owner_fact_write_permit(&owner).await?;
            let outcome = pg
                .ingest_fact_atomic(&permit, &fact_draft("renamed key note"), None)
                .await?;
            let pool = pg.pool_for_tests();

            sqlx::query(
                "CREATE TABLE proxiima_core.renamed_embed_note_v1 (
                     note_memory_id uuid PRIMARY KEY
                                    REFERENCES proxiima_core.memory (t) ON DELETE CASCADE,
                     embed_text     text NOT NULL
                 )",
            )
            .execute(pool)
            .await?;
            // Raw INSERT: a row of a table this test creates; no write path exists for it.
            sqlx::query(
                "INSERT INTO proxiima_core.renamed_embed_note_v1 (note_memory_id, embed_text)
                 VALUES ($1, 'the pilings under the north quay are sound')",
            )
            .bind(outcome.memory_id.into_inner())
            .execute(pool)
            .await?;

            let unit = |key_column: &str| MemoryEmbedUnit {
                schema_id: SchemaId::new("proxiima-test/fact-embedding-v1".into()),
                schema_version: SchemaVersion::new(1),
                kind: proxiima_core::verbs::schema::PayloadKind::Fact,
                sidecar_table: RENAMED_TABLE.to_owned(),
                column: "embed_text".to_owned(),
                key_column: key_column.to_owned(),
            };
            let items = [(owner, fact(outcome.memory_id))];

            let batched = load_embedding_texts(pool, &items, &[], &[unit(RENAMED_KEY)]).await?;
            assert_eq!(
                batched,
                vec![Some(
                    "the pilings under the north quay are sound".to_owned()
                )],
                "the batch read filters on the column the unit declares"
            );

            let single = load_embedding_text(
                pool,
                &owner,
                fact(outcome.memory_id),
                &[],
                &[unit(RENAMED_KEY)],
            )
            .await?;
            assert_eq!(
                single,
                Some("the pilings under the north quay are sound".to_owned()),
                "and so does the single-row read behind it"
            );

            // The control. `t` is what both statements used to spell
            // unconditionally, and against this table it is not a column at
            // all: without it the assertions above could pass on a fixture
            // that happened to be keyed on `t` after all.
            let wrong = load_embedding_texts(pool, &items, &[], &[unit("t")]).await;
            assert!(
                wrong.is_err(),
                "spelling the key `t` reaches no column of a sidecar keyed otherwise"
            );
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// Refuses whole inputs over `max_chars` the way a client-side cap
    /// does, and records every length offered — so a test can assert what
    /// was *sent*, not merely what came back.
    #[derive(Debug)]
    struct CappedEmbedding {
        max_chars: usize,
        model_id: &'static str,
        provider: Arc<AdmissionProvider>,
    }

    #[derive(Debug, Default)]
    struct AdmissionProvider {
        enabled: std::sync::atomic::AtomicBool,
        offered: std::sync::Mutex<Vec<usize>>,
    }

    impl AdmissionProvider {
        fn open_for_drain(&self) {
            self.enabled
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }

        fn offered(&self) -> Vec<usize> {
            self.offered.lock().expect("provider recording").clone()
        }
    }

    #[async_trait::async_trait]
    impl EmbeddingClient for CappedEmbedding {
        async fn embed(&self, text: &str) -> Result<Vec<f32>, LlmError> {
            assert!(
                self.provider
                    .enabled
                    .load(std::sync::atomic::Ordering::SeqCst),
                "memory admission must not request a provider vector"
            );
            let chars = text.chars().count();
            self.provider
                .offered
                .lock()
                .expect("provider recording")
                .push(chars);
            if chars > self.max_chars {
                return Err(LlmError::InputRefused(EmbeddingInputRefusal::LocalCap {
                    actual_chars: chars,
                    max_chars: self.max_chars,
                }));
            }
            Ok(padded_embedding([0.5, 0.6, 0.7]))
        }

        fn model_id(&self) -> &'static str {
            self.model_id
        }

        fn dim(&self) -> usize {
            EMBEDDING_DIM
        }
    }

    fn derived_request(
        owner: OwnerId,
        origins: &[MemoryId],
        text: String,
    ) -> Result<DerivedMemory, ProtocolError> {
        derived_request_at(
            owner,
            origins,
            text,
            MemoryTarget::Series(SeriesHandle::new(Uuid::now_v7())),
        )
    }

    fn derived_request_at(
        owner: OwnerId,
        origins: &[MemoryId],
        text: String,
        target: MemoryTarget,
    ) -> Result<DerivedMemory, ProtocolError> {
        DerivedMemory::abstraction(
            target,
            owner,
            text.clone(),
            AgentDerivationV1 {
                title: "long derivation".into(),
                body: text,
                tags: Vec::new(),
                idempotency_key: None,
                model_id: "test".into(),
                client_name: "test".into(),
                client_version: "1".into(),
            },
            origins.iter().copied(),
            DerivationIdentity::new(
                OperatorId::new(Uuid::now_v7()),
                InputContractId::new(Uuid::now_v7()),
            ),
        )
        .map(|memory| memory.lexical_language(LEXICAL_LANGUAGE_DEPLOYMENT_DEFAULT))
    }

    /// Engine over this storage with a capped provider, plus one origin
    /// Fact for the derived write to declare.
    async fn capped_authoring_fixture(
        pg: &crate::PgStorage,
        owner: &OwnerId,
        max_chars: usize,
    ) -> Result<(Engine, AuthzContext, MemoryId, Arc<AdmissionProvider>), Box<dyn std::error::Error>>
    {
        let user_id = owner.as_user();
        let mut draft = fact_draft("origin");
        draft.schema_id = SchemaId::new("core/agent-note-v1".into());
        let origin = ingest_note_fact(
            pg,
            owner,
            &draft,
            &proxiima_core::WriteSpaces::declined(),
            "origin",
            "origin",
        )
        .await?;
        let provider = Arc::new(AdmissionProvider::default());
        let registry = SpiiceRegistry::new().freeze_or_panic_for_tests();
        let configured_pg = pg.clone().with_spiices(&registry);
        let engine =
            Engine::new_or_panic_for_tests(registry, Arc::new(configured_pg).storage_ports())
                .with_embedding_router(routed(CappedEmbedding {
                    max_chars,
                    model_id: "stub-fact-embed",
                    provider: provider.clone(),
                }));
        let authz = authenticated_context(AuthzContext::for_subject(user_id, AuthPath::HostBearer));
        Ok((engine, authz, origin.memory_id, provider))
    }

    struct FailingDrainStorage {
        pg: Arc<crate::PgStorage>,
        release_attempts: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl EmbeddingWritePort for FailingDrainStorage {
        async fn insert_embeddings(
            &self,
            _writes: &[EmbeddingWrite<'_>],
        ) -> Result<Vec<proxiima_core::EmbeddingWriteOutcome>, StorageError> {
            Err(StorageError::Internal("embedding write failed".into()))
        }
    }

    #[async_trait::async_trait]
    impl proxiima_core::EmbeddingJobPort for FailingDrainStorage {
        async fn claim_pending_embedding_jobs(
            &self,
            limit: i64,
            skip_owners: &[OwnerId],
            skip_spaces: &[(OwnerId, EmbeddingSpace)],
        ) -> Result<Vec<proxiima_core::EmbeddingJobClaim>, StorageError> {
            self.pg
                .claim_pending_embedding_jobs(limit, skip_owners, skip_spaces)
                .await
        }

        async fn complete_embedding_job(
            &self,
            claim: &proxiima_core::EmbeddingJobClaim,
        ) -> Result<(), StorageError> {
            self.pg.complete_embedding_job(claim).await
        }

        async fn drain_vector_index_debt(&self, limit: i64) -> Result<u64, StorageError> {
            self.pg.drain_vector_index_debt(limit).await
        }

        async fn renew_embedding_jobs(
            &self,
            claims: &[proxiima_core::EmbeddingJobClaim],
        ) -> Result<u64, StorageError> {
            self.pg.renew_embedding_jobs(claims).await
        }

        async fn reclaim_stale_embedding_jobs(
            &self,
            older_than_seconds: i64,
        ) -> Result<u64, StorageError> {
            self.pg
                .reclaim_stale_embedding_jobs(older_than_seconds)
                .await
        }

        async fn fail_embedding_job(
            &self,
            claim: &proxiima_core::EmbeddingJobClaim,
            error: &str,
        ) -> Result<(), StorageError> {
            self.pg.fail_embedding_job(claim, error).await
        }

        async fn fail_embedding_job_permanently(
            &self,
            claim: &proxiima_core::EmbeddingJobClaim,
            route_revision: Option<u64>,
            error: &str,
        ) -> Result<(), StorageError> {
            self.pg
                .fail_embedding_job_permanently(claim, route_revision, error)
                .await
        }

        async fn release_embedding_jobs(
            &self,
            claims: &[proxiima_core::EmbeddingJobClaim],
            _error: &str,
        ) -> Result<(), StorageError> {
            self.release_attempts
                .fetch_add(claims.len(), std::sync::atomic::Ordering::Relaxed);
            Err(StorageError::Unavailable("embedding release failed".into()))
        }

        async fn defer_embedding_jobs(
            &self,
            claims: &[proxiima_core::EmbeddingJobClaim],
            error: &str,
        ) -> Result<(), StorageError> {
            self.pg.defer_embedding_jobs(claims, error).await
        }

        async fn enqueue_missing_embedding_jobs(
            &self,
            permit: &OwnerWritePermit,
            spaces: &proxiima_core::WriteSpaces,
            limit: i64,
            excluded: &[String],
        ) -> Result<u64, StorageError> {
            self.pg
                .enqueue_missing_embedding_jobs(permit, spaces, limit, excluded)
                .await
        }

        async fn count_embedding_job_status(
            &self,
            scope: Option<&proxiima_core::OwnerScope>,
            owner: &OwnerId,
        ) -> Result<proxiima_core::storage_ports::EmbeddingJobStatusCounts, StorageError> {
            self.pg.count_embedding_job_status(scope, owner).await
        }

        async fn embedding_job_diagnostics(
            &self,
            scope: Option<&proxiima_core::OwnerScope>,
            owner: &OwnerId,
            entities: &[MemoryId],
        ) -> Result<Vec<proxiima_core::EmbeddingJobDiagnostic>, StorageError> {
            self.pg
                .embedding_job_diagnostics(scope, owner, entities)
                .await
        }
    }

    // `Proxiima.Embeddings.claimRecovery`.
    #[tokio::test]
    async fn a_failed_release_preserves_the_drain_error_and_leaves_the_claim_to_expire()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::atomic::Ordering;

        let (pg, _database) = fresh_pg("proxiima_embed_lease").await;
        let registry = SpiiceRegistry::new().freeze_or_panic_for_tests();
        let pg = Arc::new(pg.with_spiices(&registry));
        let storage = Arc::new(FailingDrainStorage {
            pg: pg.clone(),
            release_attempts: std::sync::atomic::AtomicUsize::new(0),
        });
        let ports = pg
            .clone()
            .storage_ports_builder()
            .embedding_job(storage.clone())
            .embedding_write(storage.clone())
            .build();
        let engine = Engine::new_or_panic_for_tests(registry, ports).with_embedding_router(routed(
            RecordingBatchEmbedding {
                batch_widths: Arc::default(),
            },
        ));
        let owner = owner_fixture();
        let note = crate::test_fixtures::TestNote::new("Drain recovery", "A claim to recover")
            .create(&pg, owner)
            .await?;
        let id = note.memory_id.into_inner();
        crate::test_fixtures::enqueue_embedding_job(&pg, owner, id, STUB_SPACE.model_id()).await?;

        let error = engine
            .drain_embedding_jobs(1)
            .await
            .expect_err("embedding write failed");
        assert!(
            matches!(error, StorageError::Internal(ref cause) if cause == "embedding write failed"),
            "{error:?}"
        );
        assert_eq!(storage.release_attempts.load(Ordering::Relaxed), 1);

        let pool = pg.pool_for_tests();
        let lease = stale_claim_seconds();
        assert_eq!(reclaim_stale_embedding_jobs(pool, lease).await?, 0);
        assert_eq!(job_state(pool, id).await?.0, "processing");

        sqlx::query(
            "UPDATE proxiima_core.embedding_jobs
                SET claimed_at = now() - make_interval(secs => $2::double precision)
              WHERE entity_id = $1",
        )
        .bind(id)
        .bind(f64::from(u32::try_from(lease)?) * 2.0)
        .execute(pool)
        .await?;
        assert_eq!(reclaim_stale_embedding_jobs(pool, lease).await?, 1);
        assert_eq!(job_state(pool, id).await?.0, "pending");
        Ok(())
    }

    /// A provider shared by every Owner: it fails any call carrying `POISON`
    /// with HTTP 502 on every attempt, and refuses a text over `max_chars`
    /// the way the HTTP adapter reports an HTTP 400 its sentinel probe showed
    /// to be the input's.
    #[derive(Debug)]
    struct ProviderStub {
        max_chars: usize,
    }

    impl ProviderStub {
        fn answer(&self, text: &str) -> Result<Vec<f32>, LlmError> {
            if text.contains("POISON") {
                return Err(LlmError::Retryable {
                    status: Some(502),
                    // Keep the advertised backoff active through the test's drains.
                    retry_after: Some(std::time::Duration::from_hours(1)),
                    message: "bad gateway".into(),
                });
            }
            if text.chars().count() > self.max_chars {
                return Err(LlmError::InputRefused(EmbeddingInputRefusal::BadRequest));
            }
            Ok(padded_embedding([0.1, 0.2, 0.3]))
        }
    }

    #[async_trait::async_trait]
    impl EmbeddingClient for ProviderStub {
        async fn embed(&self, text: &str) -> Result<Vec<f32>, LlmError> {
            self.answer(text)
        }

        async fn embed_many(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, LlmError> {
            texts.iter().map(|text| self.answer(text)).collect()
        }

        fn batches_requests(&self) -> bool {
            true
        }

        fn model_id(&self) -> &'static str {
            "stub-fact-embed"
        }

        fn dim(&self) -> usize {
            EMBEDDING_DIM
        }
    }

    /// An engine over `pg`, configured with the core registry, whose drain
    /// sends `batch_size` jobs per call to `provider`. A new engine starts
    /// with the provider's client ready, as one does once a backoff has run
    /// out.
    fn provider_engine(
        pg: &Arc<crate::PgStorage>,
        provider: &Arc<ProviderStub>,
        batch_size: usize,
    ) -> Result<Engine, Box<dyn std::error::Error>> {
        let defaults = EmbeddingRuntimePolicy::default();
        let policy = EmbeddingRuntimePolicy::new(
            defaults.request_timeout(),
            batch_size,
            defaults.worker_interval(),
            defaults.stale_claim_timeout(),
        )?;
        let client: Arc<dyn EmbeddingClient> = provider.clone();
        Ok(Engine::new_or_panic_for_tests(
            SpiiceRegistry::new().freeze_or_panic_for_tests(),
            pg.clone().storage_ports(),
        )
        .with_embedding_router(Arc::new(SingleClientRouter::bind(client)?))
        .with_embedding_runtime_policy(policy))
    }

    /// A note of `owner` with its job queued after every job before it.
    async fn queued_note(
        pg: &crate::PgStorage,
        owner: OwnerId,
        body: &str,
    ) -> Result<Uuid, Box<dyn std::error::Error>> {
        let note = crate::test_fixtures::TestNote::new("queued note", body)
            .create(pg, owner)
            .await?;
        let id = note.memory_id.into_inner();
        crate::test_fixtures::enqueue_embedding_job(pg, owner, id, STUB_SPACE.model_id()).await?;
        Ok(id)
    }

    async fn retry_position(
        pool: &sqlx::PgPool,
        entity_id: Uuid,
    ) -> Result<Option<Uuid>, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT retry_position FROM proxiima_core.embedding_jobs WHERE entity_id = $1",
        )
        .bind(entity_id)
        .fetch_one(pool)
        .await
    }

    /// The job claimed first fails on every attempt while three Owners share its
    /// client. Claims withheld during backoff keep their place. Every healthy
    /// job still drains while the failing job moves to the back.
    #[tokio::test]
    async fn a_job_the_provider_always_fails_cannot_starve_the_queue()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, _database) = fresh_pg("proxiima_embed_fair").await;
        let pg = Arc::new(pg.with_spiices(&SpiiceRegistry::new().freeze_or_panic_for_tests()));
        let pool = pg.pool_for_tests();
        let provider = Arc::new(ProviderStub {
            max_chars: MIN_EMBED_INPUT_CAP_CHARS,
        });
        let [x, y, z] = [(); 3].map(|()| OwnerId::from(proxiima_core::UserId::new(Uuid::now_v7())));
        for owner in [x, y, z] {
            crate::test_fixtures::create_user(pool, owner.as_user()).await?;
        }
        let mut fresh = Vec::new();
        for (index, owner) in [z, x, y, z, x, y, z, x].into_iter().enumerate() {
            fresh.push(queued_note(&pg, owner, &format!("earlier note {index}")).await?);
        }
        let withheld = [
            queued_note(&pg, y, "second job behind the failing pair").await?,
            queued_note(&pg, y, "first job behind the failing pair").await?,
        ];
        fresh.extend(withheld);
        // The newest is claimed first.
        let partner = queued_note(&pg, x, "shares the poison's first call").await?;
        let poison = queued_note(&pg, x, "POISON fails on every attempt").await?;

        // Wait for the failing pair to publish backoff and settle before the
        // next Owner's jobs can reach provider admission.
        let batch_size = 2;
        let engine = provider_engine(&pg, &provider, batch_size)?;
        let drained = engine.drain_embedding_jobs(batch_size).await?;
        assert_eq!(drained.processed, 0);
        let poison_first = retry_position(pool, poison)
            .await?
            .expect("poison deferred");
        let partner_first = retry_position(pool, partner)
            .await?
            .expect("partner deferred");
        assert!(poison_first < partner_first, "deferral keeps claim order");
        let (status, error, _) = job_state(pool, poison).await?;
        assert_eq!(status, "pending");
        assert!(error.is_some_and(|error| error.contains("bad gateway")));
        for &id in &fresh {
            assert_eq!(
                retry_position(pool, id).await?,
                None,
                "fresh job keeps its queue position"
            );
            assert_eq!(job_state(pool, id).await?.0, "pending");
        }

        // The next Owner's route is first observed after its jobs are claimed.
        // Its call hits that same client's backoff, so the claims are released.
        let drained = engine.drain_embedding_jobs(withheld.len()).await?;
        assert_eq!((drained.processed, drained.failed), (0, 0));
        for id in withheld {
            let (status, error, unclaimed) = job_state(pool, id).await?;
            assert_eq!(status, "pending");
            assert!(unclaimed);
            assert!(error.is_some_and(|error| error.contains("embedding client is backed off")));
            assert_eq!(retry_position(pool, id).await?, None);
        }

        // The fresh jobs fill whole batches ahead of the deferred pair.
        // In the last batch, the poison fails on its own and moves back
        // again while its partner keeps its place.
        let drained = provider_engine(&pg, &provider, batch_size)?
            .drain_embedding_jobs(fresh.len() + batch_size)
            .await?;
        assert_eq!(drained.processed, fresh.len());
        for &id in &fresh {
            assert_eq!(count_jobs(pool, id).await?, 0, "drained");
        }
        let poison_second = retry_position(pool, poison).await?.expect("deferred again");
        assert!(poison_second > partner_first);
        assert_eq!(retry_position(pool, partner).await?, Some(partner_first));

        let drained = provider_engine(&pg, &provider, batch_size)?
            .drain_embedding_jobs(batch_size)
            .await?;
        assert_eq!((drained.processed, drained.failed), (1, 0));
        assert_eq!(count_jobs(pool, partner).await?, 0);
        for id in fresh.iter().chain([&partner]) {
            assert_eq!(
                count_fact_embeddings(pool, MemoryId::new(*id)).await?,
                1,
                "{id} embedded"
            );
        }
        assert_eq!(job_state(pool, poison).await?.0, "pending");
        assert!(retry_position(pool, poison).await? > Some(poison_second));
        Ok(())
    }

    #[derive(Debug, Default)]
    struct SequentialProviderStub {
        seen: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl EmbeddingClient for SequentialProviderStub {
        async fn embed(&self, text: &str) -> Result<Vec<f32>, LlmError> {
            self.seen
                .lock()
                .expect("test lock is not poisoned")
                .push(text.to_owned());
            if text.contains("FAIL") {
                return Err(LlmError::Retryable {
                    status: Some(502),
                    retry_after: None,
                    message: "bad gateway".into(),
                });
            }
            Ok(padded_embedding([0.1, 0.2, 0.3]))
        }

        fn model_id(&self) -> &'static str {
            "stub-fact-embed"
        }

        fn dim(&self) -> usize {
            EMBEDDING_DIM
        }
    }

    /// A client using the sequential `EmbeddingClient::embed_many` default
    /// settles each fresh job individually: work before a retryable failure is
    /// stored, only the failing job is deferred, and untouched tail jobs keep
    /// their fresh queue position without being sent.
    #[tokio::test]
    async fn a_sequential_client_settles_and_defers_each_job_individually()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, _database) = fresh_pg("proxiima_embed_seq").await;
        let pg = Arc::new(pg.with_spiices(&SpiiceRegistry::new().freeze_or_panic_for_tests()));
        let pool = pg.pool_for_tests();
        let owner = owner_fixture();
        let provider = Arc::new(SequentialProviderStub::default());
        // The newest is claimed first.
        let untouched = queued_note(&pg, owner, "untouched tail note").await?;
        let failing = queued_note(&pg, owner, "FAIL mid-batch note").await?;
        let first = queued_note(&pg, owner, "first healthy note").await?;

        let build_engine = || -> Result<Engine, Box<dyn std::error::Error>> {
            let defaults = EmbeddingRuntimePolicy::default();
            let policy = EmbeddingRuntimePolicy::new(
                defaults.request_timeout(),
                4,
                defaults.worker_interval(),
                defaults.stale_claim_timeout(),
            )?;
            let client: Arc<dyn EmbeddingClient> = provider.clone();
            Ok(Engine::new_or_panic_for_tests(
                SpiiceRegistry::new().freeze_or_panic_for_tests(),
                pg.clone().storage_ports(),
            )
            .with_embedding_router(Arc::new(SingleClientRouter::bind(client)?))
            .with_embedding_runtime_policy(policy))
        };

        let drained = build_engine()?.drain_embedding_jobs(100).await?;
        assert_eq!((drained.processed, drained.failed), (1, 0));
        assert_eq!(count_jobs(pool, first).await?, 0);
        assert_eq!(count_fact_embeddings(pool, MemoryId::new(first)).await?, 1);
        let failing_first = retry_position(pool, failing)
            .await?
            .expect("failing job deferred");
        assert_eq!(job_state(pool, failing).await?.0, "pending");
        assert_eq!(
            retry_position(pool, untouched).await?,
            None,
            "untouched tail job must keep its fresh position"
        );
        assert_eq!(job_state(pool, untouched).await?.0, "pending");
        {
            let seen = provider.seen.lock().expect("test lock is not poisoned");
            assert_eq!(seen.len(), 2, "untouched tail job must never be sent");
            assert!(seen[0].contains("first healthy note"));
            assert!(seen[1].contains("FAIL mid-batch note"));
        }

        // After the backoff window passes, the untouched fresh job drains ahead
        // of the deferred failing job.
        let drained = build_engine()?.drain_embedding_jobs(100).await?;
        assert_eq!((drained.processed, drained.failed), (1, 0));
        assert_eq!(count_jobs(pool, untouched).await?, 0);
        assert_eq!(
            count_fact_embeddings(pool, MemoryId::new(untouched)).await?,
            1
        );
        assert_eq!(job_state(pool, failing).await?.0, "pending");
        assert!(retry_position(pool, failing).await? > Some(failing_first));
        Ok(())
    }

    /// A text the provider refuses with a validated HTTP 400 fails alone: the
    /// others of its request are embedded one by one, and the client stays ready
    /// for the next job.
    #[tokio::test]
    async fn a_refused_text_fails_alone_without_holding_the_client_back()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, _database) = fresh_pg("proxiima_embed_400").await;
        let pg = Arc::new(pg.with_spiices(&SpiiceRegistry::new().freeze_or_panic_for_tests()));
        let pool = pg.pool_for_tests();
        let owner = owner_fixture();
        let provider = Arc::new(ProviderStub {
            max_chars: PASSAGE_CHARS - 1,
        });
        let mut notes = Vec::new();
        for index in 0..5 {
            notes.push(queued_note(&pg, owner, &format!("short note {index}")).await?);
        }
        let refused = queued_note(&pg, owner, &"x".repeat(PASSAGE_CHARS)).await?;
        for index in 5..10 {
            notes.push(queued_note(&pg, owner, &format!("short note {index}")).await?);
        }
        let engine = provider_engine(&pg, &provider, 32)?;

        let drained = engine.drain_embedding_jobs(100).await?;
        assert_eq!((drained.processed, drained.failed), (11, 1));
        assert!(drained.configuration_faults.is_empty());
        assert_eq!(job_state(pool, refused).await?.0, "failed_permanent");
        for id in notes {
            assert_eq!(count_fact_embeddings(pool, MemoryId::new(id)).await?, 1);
        }

        let next = queued_note(&pg, owner, "after the refusal").await?;
        let drained = engine.drain_embedding_jobs(100).await?;
        assert_eq!(drained.processed, 1, "a backed-off client would skip it");
        assert_eq!(count_jobs(pool, next).await?, 0);
        Ok(())
    }

    /// A text an earlier server embedded, also after this one had, is queued
    /// again once, and keeps its vector until the new ones replace it.
    #[tokio::test]
    async fn a_text_embedded_whole_is_embedded_again() -> Result<(), Box<dyn std::error::Error>> {
        let (pg, _database) = fresh_pg("proxiima_embed_cut").await;
        let pg = Arc::new(pg.with_spiices(&SpiiceRegistry::new().freeze_or_panic_for_tests()));
        let platform = pg.platform_scope_for_host();
        let pool = pg.pool_for_tests();
        let owner = owner_fixture();
        let provider = Arc::new(ProviderStub {
            max_chars: PASSAGE_CHARS,
        });
        let engine = provider_engine(&pg, &provider, 2)?;
        let long = MemoryId::new(queued_note(&pg, owner, &"word ".repeat(PASSAGE_CHARS)).await?);
        let mut notes = vec![long];
        for note in ["a short one", "another one"] {
            notes.push(MemoryId::new(queued_note(&pg, owner, note).await?));
        }
        assert_eq!(engine.drain_embedding_jobs(10).await?.processed, 3);
        let passages = usize::try_from(count_fact_embeddings(pool, long).await?)?;
        assert!(passages >= 5, "more than the two texts of a request");
        assert_chunk_ordinals(pool, long, passages).await?;

        // As a server leaves them that embeds every text whole: it moves the
        // head's version alone.
        sqlx::query(
            "WITH whole AS (UPDATE proxiima_core.embeddings
                               SET embedding_version = embedding_version + 1
                             WHERE entity_id <> $1 AND chunk_ordinal = 0),
                  gone AS (DELETE FROM proxiima_core.embeddings WHERE chunk_ordinal > 0)
             UPDATE proxiima_core.embedding_heads SET embedding_version = embedding_version + 1
              WHERE entity_id <> $1",
        )
        .bind(notes[2].into_inner())
        .execute(pool)
        .await?;
        let missing =
            super::super::list_missing_embeddings(pool, &owner, true, &STUB_SPACE, 9, &[]).await?;
        let mut missing: Vec<_> = missing.iter().map(|text| text.entity_id()).collect();
        missing.sort_unstable();
        assert_eq!(missing, [notes[0], notes[1]].map(MemoryId::into_inner));
        let queued = async || {
            let options = missing_only(100);
            reconcile_embeddings(pool, &platform, options, stale_claim_seconds()).await
        };
        assert_eq!(queued().await?.enqueued, 2);
        assert_eq!(count_fact_embeddings(pool, long).await?, 1);
        assert_eq!(engine.drain_embedding_jobs(10).await?.processed, 2);
        assert_chunk_ordinals(pool, long, passages).await?;
        for note in &notes[1..] {
            assert_eq!(count_fact_embeddings(pool, *note).await?, 1);
        }
        assert_eq!(queued().await?.enqueued, 0);
        Ok(())
    }

    /// A text can have vectors of two models. The one its owner is asked with
    /// chooses the passage, not one another owner of the recall is asked with.
    #[tokio::test]
    async fn a_passage_is_chosen_by_what_its_own_owner_was_asked()
    -> Result<(), Box<dyn std::error::Error>> {
        use proxiima_core::embedding::AskedVector;
        use proxiima_core::storage_ports::EmbeddingTextPort;

        let (pg, _database) = fresh_pg("proxiima_nearest_passage").await;
        let pg = Arc::new(pg.with_spiices(&SpiiceRegistry::new().freeze_or_panic_for_tests()));
        let pool = pg.pool_for_tests();
        let owner = owner_fixture();
        let other = OwnerId::from(proxiima_core::UserId::new(Uuid::now_v7()));
        let provider = Arc::new(ProviderStub {
            max_chars: PASSAGE_CHARS,
        });
        let sentence = |of: char| format!("{}.", String::from(of).repeat(PASSAGE_CHARS - 1));
        let body = ['a', 'b', 'c'].map(sentence).join(" ");
        let note = queued_note(&pg, owner, &body).await?;
        let engine = provider_engine(&pg, &provider, 8)?;
        assert_eq!(engine.drain_embedding_jobs(8).await?.processed, 1);
        // The next model has them too. Its nearest is the last, theirs the one before.
        let near = padded_embedding([0.0, 0.0, 1.0]);
        for statement in [
            "INSERT INTO proxiima_core.embedding_heads
                 (entity_id, model_id, dim, embedding_version, owner_id, passages_version)
             SELECT entity_id, 'next', dim, embedding_version, owner_id, passages_version
               FROM proxiima_core.embedding_heads",
            "INSERT INTO proxiima_core.embeddings
                 (entity_id, model_id, embedding_version, owner_id, dim, chunk_ordinal, vec)
             SELECT entity_id, 'next', embedding_version, owner_id, dim, chunk_ordinal, vec
               FROM proxiima_core.embeddings",
        ] {
            sqlx::query(statement).execute(pool).await?;
        }
        let last: i32 = sqlx::query_scalar(
            "UPDATE proxiima_core.embeddings e SET vec = $1
               FROM (SELECT max(chunk_ordinal) AS last FROM proxiima_core.embeddings) m
              WHERE e.chunk_ordinal = m.last - (e.model_id <> 'next')::integer
          RETURNING m.last",
        )
        .bind(pgvector::Vector::from(near.clone()))
        .fetch_one(pool)
        .await?;

        let next = EmbeddingSpace::new("next", EmbeddingDim::D1024);
        let asked = |owner: OwnerId, vector: SpaceVector| AskedVector {
            owners: vec![owner],
            vector,
        };
        let theirs = || stub_vector(near.clone());
        let by_next = || SpaceVector::new(next.clone(), near.clone()).expect("a vector");
        let memory = EmbeddableEntityRef::Memory {
            kind: MemoryKind::Fact,
            memory_id: MemoryId::new(note),
        };
        let scope = proxiima_core::test_fixtures::owner_scope_for_tests(&[owner, other]);
        let shown = async |asked: Vec<AskedVector>| {
            pg.nearest_passages(Some(&scope), &[(owner, memory)], &asked)
                .await
                .map(|found| found.first().and_then(|passage| passage.within("", &body)))
        };
        let of = |nr: usize| Some(nr * (PASSAGE_CHARS + 1)..(nr + 1) * (PASSAGE_CHARS + 1) - 1);
        assert!(last >= 2, "a passage for each sentence");
        let own = vec![asked(owner, theirs()), asked(other, by_next())];
        assert_eq!(shown(own).await?, of(1));
        assert_eq!(shown(vec![asked(owner, by_next())]).await?, of(2));
        assert_eq!(shown(vec![asked(other, by_next())]).await?, None);
        Ok(())
    }

    async fn count_jobs(pool: &sqlx::PgPool, entity_id: Uuid) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT count(*)::bigint
               FROM proxiima_core.embedding_jobs
              WHERE entity_id = $1",
        )
        .bind(entity_id)
        .fetch_one(pool)
        .await
    }

    /// A long derived unit is admitted with a durable job before any provider
    /// request. The drain embeds it passage by passage, in text order.
    #[tokio::test]
    async fn author_derived_queues_before_the_provider_then_drains_every_passage()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_embed").await;
        let _platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let owner = owner_fixture();
            let cap = MIN_EMBED_INPUT_CAP_CHARS;
            let (engine, authz, origin, provider) =
                capped_authoring_fixture(&pg, &owner, cap).await?;
            let origins = [origin];
            let pool = pg.pool_for_tests();

            let outcome = engine
                .derive_memory(
                    &authz,
                    derived_request(owner, &origins, "a".repeat(cap * 3))?,
                )
                .await?;

            assert!(
                outcome.embedding_deferred,
                "an admitted embeddable text reports its queued work"
            );
            let missing =
                super::super::list_missing_embeddings(pool, &owner, true, &STUB_SPACE, 16, &[])
                    .await?;
            assert!(
                missing
                    .iter()
                    .any(|head| head.entity_id() == outcome.memory_id.into_inner()),
                "derived heads are candidates"
            );
            assert_eq!(
                count_jobs(pool, outcome.memory_id.into_inner()).await?,
                1,
                "the memory and its job land together"
            );
            assert_eq!(
                load_embedding_head_version(
                    pool,
                    EntityKind::Abstraction,
                    outcome.memory_id.into_inner(),
                    "stub-fact-embed"
                )
                .await?,
                None,
                "admission publishes no provider vector"
            );
            assert!(provider.offered().is_empty());
            provider.open_for_drain();
            let drained = engine.drain_embedding_jobs(1).await?;
            assert_eq!((drained.processed, drained.failed), (1, 0));
            assert_eq!(count_jobs(pool, outcome.memory_id.into_inner()).await?, 0);
            let offered = provider.offered();
            assert!(offered.len() > cap * 3 / PASSAGE_CHARS, "{offered:?}");
            assert!(
                offered.iter().all(|chars| *chars <= PASSAGE_CHARS),
                "no more than a passage is ever sent: {offered:?}"
            );
            assert_chunk_ordinals(pool, outcome.memory_id, offered.len()).await?;
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// Ordinary derived admission never calls the provider. Queued text is
    /// embedded by the drain after the row has committed.
    #[tokio::test]
    async fn author_derived_queues_the_vector_without_a_mode_choice()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_embed").await;
        let _platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let owner = owner_fixture();
            let cap = MIN_EMBED_INPUT_CAP_CHARS;
            let (engine, authz, origin, provider) =
                capped_authoring_fixture(&pg, &owner, cap).await?;
            let origins = [origin];
            let pool = pg.pool_for_tests();

            let outcome = engine
                .derive_memory(
                    &authz,
                    derived_request(owner, &origins, "q".repeat(cap * 3))?,
                )
                .await?;

            assert!(outcome.embedding_deferred, "the write reports the queue");
            assert!(
                provider.offered().is_empty(),
                "no provider call before the write"
            );
            assert_eq!(
                job_state(pool, outcome.memory_id.into_inner()).await?,
                ("pending".to_owned(), None, true),
                "the job is enqueued with the row"
            );
            provider.open_for_drain();
            let drained = engine.drain_embedding_jobs(1).await?;
            assert_eq!((drained.processed, drained.failed), (1, 0));
            let offered = provider.offered();
            assert!(offered.len() > 1, "the queued text has several passages");
            assert_chunk_ordinals(pool, outcome.memory_id, offered.len()).await?;
            assert_eq!(
                load_embedding_head_version(
                    pool,
                    EntityKind::Abstraction,
                    outcome.memory_id.into_inner(),
                    "stub-fact-embed"
                )
                .await?,
                Some(1),
                "the drain landed the vector"
            );
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// A provider's eventual input refusal cannot affect admission. Only the
    /// drain fails a queued text for good that is refused.
    #[tokio::test]
    async fn author_derived_defers_a_text_the_provider_will_refuse()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_embed").await;
        let _platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let owner = owner_fixture();
            let (engine, authz, origin, provider) =
                capped_authoring_fixture(&pg, &owner, 1).await?;
            let origins = [origin];
            let pool = pg.pool_for_tests();

            let outcome = engine
                .derive_memory(
                    &authz,
                    derived_request(owner, &origins, "a".repeat(PASSAGE_CHARS * 3))?,
                )
                .await?;

            assert!(
                outcome.embedding_deferred,
                "a text that will be refused still defers to a job"
            );
            assert_eq!(
                job_state(pool, outcome.memory_id.into_inner()).await?,
                ("pending".to_owned(), None, true),
                "the job is enqueued with the row"
            );
            assert_eq!(
                load_embedding_head_version(
                    pool,
                    EntityKind::Abstraction,
                    outcome.memory_id.into_inner(),
                    "stub-fact-embed"
                )
                .await?,
                None,
                "no vector was written"
            );
            assert!(provider.offered().is_empty());
            provider.open_for_drain();
            let drained = engine.drain_embedding_jobs(1).await?;
            assert_eq!((drained.processed, drained.failed), (1, 1));
            assert_eq!(
                job_state(pool, outcome.memory_id.into_inner()).await?.0,
                "failed_permanent"
            );
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }
    fn interpretation_request(owner: OwnerId, subject: MemoryId) -> DerivedMemory {
        DerivedMemory::interpretation(
            MemoryTarget::Series(SeriesHandle::new(Uuid::now_v7())),
            owner,
            "a grounded claim",
            proxiima_core::InterpretationV1::fixture(
                "a grounded claim",
                80,
                [(subject, proxiima_core::MemoryKind::Abstraction)],
            ),
        )
    }

    async fn memory_count(pool: &sqlx::PgPool) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar("SELECT count(*)::bigint FROM proxiima_core.memory")
            .fetch_one(pool)
            .await
    }

    async fn assert_pending_admissions(
        pool: &sqlx::PgPool,
        outcomes: &[proxiima_core::DerivedMemoryOutcome],
    ) -> Result<(), Box<dyn std::error::Error>> {
        for outcome in outcomes {
            assert!(outcome.embedding_deferred);
            assert!(!outcome.idempotent_replay);
            assert_eq!(
                job_state(pool, outcome.memory_id.into_inner()).await?,
                ("pending".into(), None, true)
            );
            assert_eq!(count_fact_embeddings(pool, outcome.memory_id).await?, 0);
        }
        Ok(())
    }

    #[tokio::test]
    async fn author_derived_batch_revision_and_open_units_never_call_provider()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_admission").await;
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let owner = owner_fixture();
            let (engine, authz, origin, provider) =
                capped_authoring_fixture(&pg, &owner, MIN_EMBED_INPUT_CAP_CHARS).await?;
            let pool = pg.pool_for_tests();
            let request = derived_request(owner, &[origin], "first conclusion".into())?;
            let first = engine.derive_memory(&authz, request.clone()).await?;
            let revision = engine
                .derive_memory(
                    &authz,
                    derived_request_at(
                        owner,
                        &[origin],
                        "revised conclusion".into(),
                        MemoryTarget::Revision(first.memory_id),
                    )?,
                )
                .await?;
            assert_ne!(first.memory_id, revision.memory_id);
            assert_eq!((first.edge_count, revision.edge_count), (1, 1));
            let replay = engine.derive_memory(&authz, request).await?;
            assert!(replay.idempotent_replay);
            assert!(!replay.embedding_deferred, "replay queues no new work");
            assert_eq!(replay.memory_id, revision.memory_id);

            let mut unit = engine.unit_of_work(&authz).await?;
            let batch = unit
                .derive_memories([
                    derived_request(owner, &[origin], "batch one".into())?,
                    derived_request(owner, &[origin], "batch two".into())?,
                ])
                .await?;
            unit.commit().await?;
            assert!(batch.iter().all(|outcome| outcome.edge_count == 1));

            let mut unit = engine.unit_of_work(&authz).await?;
            unit.advisory_xact_lock(487).await?;
            let open = unit
                .derive_memory(derived_request(
                    owner,
                    &[origin],
                    "open transaction".into(),
                )?)
                .await?;
            let claim = unit
                .derive_memory(interpretation_request(owner, open.memory_id))
                .await?;
            assert_eq!((open.edge_count, claim.edge_count), (1, 1));
            unit.commit().await?;
            let mut accepted = vec![first, revision, open, claim];
            accepted.extend(batch);
            assert_pending_admissions(pool, &accepted).await?;

            let mut rollback = engine.unit_of_work(&authz).await?;
            let abandoned = rollback
                .derive_memory(derived_request(owner, &[origin], "rolled back".into())?)
                .await?;
            assert!(abandoned.embedding_deferred);
            drop(rollback);
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM proxiima_core.memory WHERE t = $1)",
            )
            .bind(abandoned.memory_id.into_inner())
            .fetch_one(pool)
            .await?;
            assert!(!exists);
            assert_eq!(count_jobs(pool, abandoned.memory_id.into_inner()).await?, 0);
            assert!(provider.offered().is_empty());
            provider.open_for_drain();
            let drained = engine.drain_embedding_jobs(16).await?;
            assert_eq!((drained.processed, drained.failed), (accepted.len(), 0));
            for outcome in accepted {
                assert_eq!(count_fact_embeddings(pool, outcome.memory_id).await?, 1);
                assert_eq!(count_jobs(pool, outcome.memory_id.into_inner()).await?, 0);
            }
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    fn moving_admission_router(
        owner: OwnerId,
        provider: &Arc<AdmissionProvider>,
    ) -> Result<Arc<proxiima_core::test_fixtures::TestEmbeddingRouter>, Box<dyn std::error::Error>>
    {
        let client = |model_id| {
            proxiima_core::BoundEmbeddingClient::bind(Arc::new(CappedEmbedding {
                max_chars: MIN_EMBED_INPUT_CAP_CHARS,
                model_id,
                provider: provider.clone(),
            }))
        };
        let router = Arc::new(proxiima_core::test_fixtures::TestEmbeddingRouter::default());
        router.set_route(
            owner,
            proxiima_core::EmbeddingRoute::moving(
                Some(client("stub-fact-embed")?),
                client("next-fact-embed")?,
            )?,
        );
        Ok(router)
    }

    #[tokio::test]
    async fn author_derived_and_fact_queue_both_spaces_but_schema_and_no_route_queue_none()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_admission").await;
        let result: Result<(), Box<dyn std::error::Error>> =
            async {
                let owner = owner_fixture();
                let (engine, authz, origin, provider) =
                    capped_authoring_fixture(&pg, &owner, MIN_EMBED_INPUT_CAP_CHARS).await?;
                let router = moving_admission_router(owner, &provider)?;
                let moving = proxiima_core::EmbeddingRouter::route(router.as_ref(), &owner).await?;
                let engine = engine.with_embedding_router(router.clone());
                let derived = engine
                    .derive_memory(
                        &authz,
                        derived_request(owner, &[origin], "moving conclusion".into())?,
                    )
                    .await?;
                assert!(derived.embedding_deferred);
                let payload = proxiima_core::AgentNoteV1 {
                    note_id: Uuid::now_v7(),
                    title: "moving fact".into(),
                    body: "a fact".into(),
                    tags: Vec::new(),
                    idempotency_key: None,
                };
                let fact = engine
                    .ingest_fact(
                        &authz,
                        proxiima_core::FactWrite::new(owner, "admission", &payload),
                    )
                    .await?;
                let pool = pg.pool_for_tests();
                for memory_id in [derived.memory_id, fact.memory_id] {
                    let jobs: Vec<(String, i64, String)> = sqlx::query_as(
                    "SELECT model_id, dim::bigint, status::text FROM proxiima_core.embedding_jobs
                     WHERE entity_id = $1 ORDER BY model_id",
                ).bind(memory_id.into_inner()).fetch_all(pool).await?;
                    assert_eq!(
                        jobs,
                        vec![
                            ("next-fact-embed".into(), 1024, "pending".into()),
                            ("stub-fact-embed".into(), 1024, "pending".into()),
                        ]
                    );
                }
                let episode = proxiima_core::WriteActV1 {
                    episode_id: Uuid::now_v7(),
                };
                let no_embed = engine
                    .ingest_fact(
                        &authz,
                        proxiima_core::FactWrite::new(owner, "admission", &episode),
                    )
                    .await?;
                assert_eq!(count_jobs(pool, no_embed.memory_id.into_inner()).await?, 0);
                router.set_owner(owner, None);
                let no_route = engine
                    .derive_memory(
                        &authz,
                        derived_request(owner, &[origin], "lexical only".into())?,
                    )
                    .await?;
                assert!(!no_route.embedding_deferred);
                assert_eq!(count_jobs(pool, no_route.memory_id.into_inner()).await?, 0);
                router.refuse(owner, "route policy refuses this owner");
                let before = memory_count(pool).await?;
                assert!(engine.derive_memory(&authz,
                derived_request(owner, &[origin], "refused".into())?,
            ).await.is_err());
                assert_eq!(memory_count(pool).await?, before);
                assert!(provider.offered().is_empty());
                router.set_route(owner, moving);
                provider.open_for_drain();
                let drained = engine.drain_embedding_jobs(16).await?;
                // The derived memory and the fact in both spaces, and the
                // drain's catch-up of the Owner the route-less write left
                // owed queues the origin and that write in both
                // (`Proxiima.Embeddings.catchUpOwed`).
                assert_eq!((drained.processed, drained.failed), (8, 0));
                Ok(())
            }
            .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    #[tokio::test]
    async fn author_derived_job_failure_rolls_back_memory_provenance_and_sidecar()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_admission").await;
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let owner = owner_fixture();
            let (engine, authz, origin, provider) =
                capped_authoring_fixture(&pg, &owner, MIN_EMBED_INPUT_CAP_CHARS).await?;
            let pool = pg.pool_for_tests();
            sqlx::query("CREATE FUNCTION public.refuse_admission_job() RETURNS trigger
                         LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'job insertion refused'; END $$")
                .execute(pool).await?;
            sqlx::query("CREATE TRIGGER refuse_admission_job BEFORE INSERT
                         ON proxiima_core.embedding_jobs FOR EACH ROW
                         EXECUTE FUNCTION public.refuse_admission_job()")
                .execute(pool).await?;
            let before: (i64, i64, i64, i64) = sqlx::query_as(
                "SELECT (SELECT count(*) FROM proxiima_core.memory),
                        (SELECT count(*) FROM proxiima_core.agent_derivation_v1),
                        (SELECT count(*) FROM proxiima_core.content),
                        (SELECT count(*) FROM proxiima_core.embedding_jobs)",
            ).fetch_one(pool).await?;
            let refused = engine.derive_memory(&authz,
                derived_request(owner, &[origin], "atomic conclusion".into())?,
            ).await;
            let error = refused.expect_err("the job trigger must refuse this admission");
            assert!(error.message.contains("SQLSTATE P0001"), "{error}");
            let after: (i64, i64, i64, i64) = sqlx::query_as(
                "SELECT (SELECT count(*) FROM proxiima_core.memory),
                        (SELECT count(*) FROM proxiima_core.agent_derivation_v1),
                        (SELECT count(*) FROM proxiima_core.content),
                        (SELECT count(*) FROM proxiima_core.embedding_jobs)",
            ).fetch_one(pool).await?;
            assert_eq!(after, before, "job failure rolls back the entire admission");
            assert!(provider.offered().is_empty());
            Ok(())
        }.await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// When the platform pool is exhausted, `reconcile_embeddings_with_platform_until`
    /// interrupts connection acquisition immediately on stop and admits no
    /// write once the held connection is released.
    #[tokio::test]
    async fn reconcile_until_interrupts_pool_contention_without_admitting_writes()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::time::Duration;
        let (pg, db_name) = fresh_pg("proxiima_spg_reconcile_pool_stop").await;
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let owner = owner_fixture();
            seed_uncovered_heads(pg.pool_for_tests(), &owner, 3).await?;

            // Build a 1-connection platform pool so acquiring one connection
            // deterministically exhausts it.
            let (_runtime_url, platform_url) =
                proxiima_pg_testkit::split_role_urls(&db_name).await?;
            let single_pool = sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .acquire_timeout(Duration::from_secs(30))
                .connect(&platform_url)
                .await?;
            let single_platform =
                crate::PgPlatformScope::new(single_pool.clone(), &["proxiima_core"]).await?;
            let held = single_pool.acquire().await?;

            let (stop_tx, stop) = proxiima_core::storage_ports::ReconcileStop::channel();
            let task = tokio::spawn({
                let single_pool = single_pool.clone();
                let single_platform = single_platform.clone();
                let stop = stop.clone();
                async move {
                    super::super::reconcile_embeddings_with_platform_until(
                        &single_pool,
                        &single_platform,
                        missing_only(100),
                        stale_claim_seconds(),
                        &stop,
                        &proxiima_core::storage_ports::ReconcileCursor::default(),
                    )
                    .await
                }
            });
            // Let the reconcile task block waiting on the exhausted pool.
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(
                !task.is_finished(),
                "reconcile must be waiting on the exhausted platform pool"
            );

            stop_tx.stop();
            let outcome = tokio::time::timeout(Duration::from_secs(2), task)
                .await
                .expect("stop interrupts pool wait immediately")??;
            assert_eq!(
                outcome,
                proxiima_core::ReconcileUntilOutcome::Stopped(
                    proxiima_core::EmbeddingReconcileOutcome::default()
                )
            );

            // Releasing the held connection must leave the queue empty: no
            // deferred write was admitted after stop.
            drop(held);
            tokio::time::sleep(Duration::from_millis(50)).await;
            let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM proxiima_core.embedding_jobs")
                .fetch_one(pg.pool_for_tests())
                .await?;
            assert_eq!(jobs, 0, "no write admitted after stop during pool wait");

            single_pool.close().await;
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// An admitted reconcile write blocked on a PostgreSQL lock respects the
    /// remaining startup budget via transaction-local `lock_timeout` and
    /// `statement_timeout`, rolling back and returning promptly at deadline
    /// expiry instead of waiting for the 5-minute default statement timeout.
    #[tokio::test]
    async fn reconcile_until_aborts_and_rolls_back_locked_write_at_deadline()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::time::Duration;
        let (pg, db_name) = fresh_pg("proxiima_spg_reconcile_lock_deadline").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owner = owner_fixture();
            seed_uncovered_heads(pool, &owner, 3).await?;

            // Hold an advisory lock on a dedicated connection and block
            // embedding_jobs INSERTs behind it past the budget deadline.
            let mut holder = pool.acquire().await?;
            sqlx::query("SELECT pg_advisory_lock(4242, 7)")
                .execute(&mut *holder)
                .await?;
            sqlx::raw_sql(
                "CREATE FUNCTION public.hold_reconcile_for_deadline() RETURNS trigger
                 LANGUAGE plpgsql AS $$
                 BEGIN
                     PERFORM pg_advisory_lock(4242, 7);
                     PERFORM pg_advisory_unlock(4242, 7);
                     RETURN NULL;
                 END $$;
                 CREATE TRIGGER hold_reconcile_for_deadline_trig
                 AFTER INSERT ON proxiima_core.embedding_jobs
                 FOR EACH STATEMENT
                 EXECUTE FUNCTION public.hold_reconcile_for_deadline();",
            )
            .execute(pool)
            .await?;

            // The shortest budget that leaves PostgreSQL's transaction
            // timeout the whole cleanup reserve before the client deadline.
            // A shorter one keeps a quarter of itself, and a timeout FATAL
            // that arrives later than that (about 140 ms on a Darwin
            // worker) loses to the client deadline: Unsettled (#861).
            let (_tx, stop) = proxiima_core::storage_ports::ReconcileStop::channel();
            let stop =
                stop.with_deadline_from_arm(super::super::reconcile::deadline_budget_from_arm());
            let started = tokio::time::Instant::now();
            let outcome = tokio::time::timeout(
                Duration::from_secs(5),
                super::super::reconcile_embeddings_with_platform_until(
                    pool,
                    &platform,
                    missing_only(100),
                    stale_claim_seconds(),
                    &stop,
                    &proxiima_core::storage_ports::ReconcileCursor::default(),
                ),
            )
            .await
            .expect("locked write must abort at the deadline, not hang")?;
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "transaction-local timeout returned promptly: {:?}",
                started.elapsed()
            );
            assert_eq!(
                outcome,
                proxiima_core::ReconcileUntilOutcome::Stopped(
                    proxiima_core::EmbeddingReconcileOutcome::default()
                )
            );

            // Release the lock afterward: the aborted transaction already
            // rolled back so zero jobs were committed.
            sqlx::query("SELECT pg_advisory_unlock(4242, 7)")
                .execute(&mut *holder)
                .await?;
            drop(holder);
            let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM proxiima_core.embedding_jobs")
                .fetch_one(pool)
                .await?;
            assert_eq!(jobs, 0, "aborted write rolled back cleanly");
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// An explicit PostgreSQL cancellation (`pg_cancel_backend`, SQLSTATE 57014
    /// `"user request"`) before the deadline must roll back and propagate as an
    /// error rather than returning partial success (`Ok`).
    #[tokio::test]
    async fn reconcile_until_propagates_explicit_pg_cancel_before_deadline()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::time::Duration;
        let (pg, db_name) = fresh_pg("proxiima_spg_reconcile_cancel_err").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owner = owner_fixture();
            seed_uncovered_heads(pool, &owner, 3).await?;

            let mut holder = pool.acquire().await?;
            sqlx::query("SELECT pg_advisory_lock(4242, 8)")
                .execute(&mut *holder)
                .await?;
            sqlx::raw_sql(
                "CREATE FUNCTION public.hold_reconcile_for_cancel() RETURNS trigger
                 LANGUAGE plpgsql AS $$
                 BEGIN
                     PERFORM pg_advisory_lock(4242, 8);
                     PERFORM pg_advisory_unlock(4242, 8);
                     RETURN NULL;
                 END $$;
                 CREATE TRIGGER hold_reconcile_for_cancel_trig
                 AFTER INSERT ON proxiima_core.embedding_jobs
                 FOR EACH STATEMENT
                 EXECUTE FUNCTION public.hold_reconcile_for_cancel();",
            )
            .execute(pool)
            .await?;

            let (_tx, stop) = proxiima_core::storage_ports::ReconcileStop::channel();
            let stop = stop.with_deadline(tokio::time::Instant::now() + Duration::from_secs(30));
            let task = tokio::spawn({
                let pool = pool.clone();
                let platform = platform.clone();
                async move {
                    super::super::reconcile_embeddings_with_platform_until(
                        &pool,
                        &platform,
                        missing_only(100),
                        stale_claim_seconds(),
                        &stop,
                        &proxiima_core::storage_ports::ReconcileCursor::default(),
                    )
                    .await
                }
            });

            // Wait until the reconcile backend is blocked on our advisory lock,
            // then cancel it explicitly well before the 30-second deadline.
            let blocked_pid: i32 = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let pid: Option<i32> = sqlx::query_scalar(
                        "SELECT pid FROM pg_locks
                          WHERE locktype = 'advisory'
                            AND classid = 4242
                            AND objid = 8
                            AND NOT granted
                          LIMIT 1",
                    )
                    .fetch_optional(pool)
                    .await?;
                    if let Some(pid) = pid {
                        return Ok::<_, sqlx::Error>(pid);
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("reconcile blocked on lock")?;

            sqlx::query("SELECT pg_cancel_backend($1)")
                .bind(blocked_pid)
                .execute(pool)
                .await?;

            let err = tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .expect("canceled query returns promptly")?
                .expect_err("explicit pg_cancel_backend must propagate as Err, not Ok");
            assert!(err.to_string().contains("57014"), "{err}");

            sqlx::query("SELECT pg_advisory_unlock(4242, 8)")
                .execute(&mut *holder)
                .await?;
            drop(holder);
            let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM proxiima_core.embedding_jobs")
                .fetch_one(pool)
                .await?;
            assert_eq!(jobs, 0, "canceled write rolled back cleanly");
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// Even when a write statement completes before PostgreSQL aborts it,
    /// `settle_reconcile_tx` checks the absolute deadline before sending
    /// `COMMIT` and rolls back instead of committing past the deadline.
    #[tokio::test]
    async fn reconcile_until_rolls_back_instead_of_committing_past_deadline()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::time::Duration;
        let (pg, db_name) = fresh_pg("proxiima_spg_reconcile_precommit_deadline").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owner = owner_fixture();
            seed_uncovered_heads(pool, &owner, 1).await?;

            let (_tx, stop) = proxiima_core::storage_ports::ReconcileStop::channel();
            let expired =
                stop.with_deadline(tokio::time::Instant::now() - Duration::from_millis(1));
            let committed =
                super::super::reconcile::settle_reconcile_tx_for_tests(&platform, &expired).await?;
            assert!(!committed, "expired deadline must roll back before COMMIT");

            let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM proxiima_core.embedding_jobs")
                .fetch_one(pool)
                .await?;
            assert_eq!(jobs, 0, "rolled-back write must not be committed");
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// A transaction PostgreSQL ends with `transaction_timeout` after the
    /// scan's deadline has passed settles as an ordinary expiry: confirming
    /// that its backend exited gets its own bound from the timeout, not what
    /// is left of the deadline (here nothing). Before, the confirmation shared
    /// the deadline and an ordinary expiry read as unsettled, which ended the
    /// embedding worker.
    #[tokio::test]
    async fn a_transaction_timeout_after_the_deadline_settles_as_expired()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::time::Duration;
        let (pg, db_name) = fresh_pg("proxiima_spg_reconcile_timeout_settles").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let (_tx, stop) = proxiima_core::storage_ports::ReconcileStop::channel();
            let expired =
                stop.with_deadline(tokio::time::Instant::now() - Duration::from_millis(1));
            assert!(
                super::super::reconcile::settle_transaction_timeout_for_tests(&platform, &expired)
                    .await?,
                "the timed-out backend's exit is confirmed and the pass ends DeadlineExpired"
            );
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// When a PostgreSQL 17/18 session already has a nonzero
    /// `transaction_timeout` (such as 60s), `apply_transaction_deadline_timeouts`
    /// disarms and rearms the active timer to the shorter startup budget so a
    /// locked write still aborts with `25P04` at the budget deadline rather
    /// than waiting for the longer session timer.
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn reconcile_until_rearms_nonzero_session_transaction_timeout()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::time::Duration;
        let (pg, db_name) = fresh_pg("proxiima_spg_reconcile_rearm_tx_timeout").await;
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owner = owner_fixture();
            seed_uncovered_heads(pool, &owner, 3).await?;

            let (_runtime_url, platform_url) =
                proxiima_pg_testkit::split_role_urls(&db_name).await?;
            let session_pool = sqlx::postgres::PgPoolOptions::new()
                .max_connections(2)
                .after_connect(|conn, _meta| {
                    Box::pin(async move {
                        sqlx::query("SET transaction_timeout = '60s'")
                            .execute(&mut *conn)
                            .await?;
                        sqlx::query("SET statement_timeout = '5min'")
                            .execute(&mut *conn)
                            .await?;
                        Ok(())
                    })
                })
                .connect(&platform_url)
                .await?;
            let session_platform =
                crate::PgPlatformScope::new(session_pool.clone(), &["proxiima_core"]).await?;

            let mut holder = pool.acquire().await?;
            sqlx::query("SELECT pg_advisory_lock(4242, 9)")
                .execute(&mut *holder)
                .await?;
            sqlx::raw_sql(
                "CREATE FUNCTION public.hold_reconcile_rearm() RETURNS trigger
                 LANGUAGE plpgsql AS $$
                 BEGIN
                     PERFORM pg_advisory_lock(4242, 9);
                     PERFORM pg_advisory_unlock(4242, 9);
                     RETURN NULL;
                 END $$;
                 CREATE TRIGGER hold_reconcile_rearm_trig
                 AFTER INSERT ON proxiima_core.embedding_jobs
                 FOR EACH STATEMENT
                 EXECUTE FUNCTION public.hold_reconcile_rearm();",
            )
            .execute(pool)
            .await?;

            // The shortest budget that leaves the timeout's FATAL the whole
            // cleanup reserve (#861); still far below the 60s session timer.
            let (_tx, stop) = proxiima_core::storage_ports::ReconcileStop::channel();
            let stop =
                stop.with_deadline_from_arm(super::super::reconcile::deadline_budget_from_arm());
            let started = tokio::time::Instant::now();
            let outcome = tokio::time::timeout(
                Duration::from_secs(5),
                super::super::reconcile_embeddings_with_platform_until(
                    &session_pool,
                    &session_platform,
                    missing_only(100),
                    stale_claim_seconds(),
                    &stop,
                    &proxiima_core::storage_ports::ReconcileCursor::default(),
                ),
            )
            .await
            .expect("rearmed transaction_timeout must abort at the budget, not 60s")?;
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "rearmed transaction_timeout returned promptly: {:?}",
                started.elapsed()
            );
            assert_eq!(
                outcome,
                proxiima_core::ReconcileUntilOutcome::Stopped(
                    proxiima_core::EmbeddingReconcileOutcome::default()
                )
            );

            // A tighter session transaction_timeout (150ms < 5s startup budget)
            // must be preserved (never widened to 5s) and propagate as Err.
            let tight_pool = sqlx::postgres::PgPoolOptions::new()
                .max_connections(2)
                .after_connect(|conn, _meta| {
                    Box::pin(async move {
                        sqlx::query("SET transaction_timeout = '150ms'")
                            .execute(&mut *conn)
                            .await?;
                        Ok(())
                    })
                })
                .connect(&platform_url)
                .await?;
            let tight_platform =
                crate::PgPlatformScope::new(tight_pool.clone(), &["proxiima_core"]).await?;
            let (_tx2, long_stop) = proxiima_core::storage_ports::ReconcileStop::channel();
            let long_stop =
                long_stop.with_deadline(tokio::time::Instant::now() + Duration::from_secs(5));
            let tight_started = tokio::time::Instant::now();
            let tight_err = tokio::time::timeout(
                Duration::from_secs(3),
                super::super::reconcile_embeddings_with_platform_until(
                    &tight_pool,
                    &tight_platform,
                    missing_only(100),
                    stale_claim_seconds(),
                    &long_stop,
                    &proxiima_core::storage_ports::ReconcileCursor::default(),
                ),
            )
            .await
            .expect("tighter 150ms session transaction_timeout must not be widened")
            .expect_err("tighter session transaction_timeout before deadline must return Err");
            assert!(
                tight_started.elapsed() < Duration::from_secs(2),
                "tighter session timeout fired promptly: {:?}",
                tight_started.elapsed()
            );
            assert!(
                tight_err.to_string().contains("25P04"),
                "expected transaction_timeout SQLSTATE 25P04, got: {tight_err}"
            );
            tight_pool.close().await;

            sqlx::query("SELECT pg_advisory_unlock(4242, 9)")
                .execute(&mut *holder)
                .await?;
            drop(holder);
            let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM proxiima_core.embedding_jobs")
                .fetch_one(pool)
                .await?;
            assert_eq!(jobs, 0, "aborted write rolled back cleanly");

            // Also prove server-side transaction_timeout rearm directly (with
            // no client-side deadline wrapper) fires SQLSTATE 25P04 near 150ms
            // rather than waiting out the session's 60s default.
            let mut raw = session_pool.acquire().await?;
            sqlx::query("BEGIN").execute(&mut *raw).await?;
            let tx_capped = super::super::reconcile::apply_transaction_deadline_timeouts_for_tests(
                &mut raw, 150,
            )
            .await?;
            assert!(tx_capped, "longer 60s session timer must be rearmed");
            let server_started = tokio::time::Instant::now();
            let sleep_err = sqlx::query("SELECT pg_sleep(5)")
                .execute(&mut *raw)
                .await
                .expect_err("server-side rearmed transaction_timeout must abort pg_sleep");
            assert!(
                server_started.elapsed() < Duration::from_secs(2),
                "server-side 25P04 fired promptly: {:?}",
                server_started.elapsed()
            );
            let sqlx::Error::Database(db) = sleep_err else {
                panic!("expected Database error 25P04, got: {sleep_err:?}");
            };
            assert_eq!(db.code().as_deref(), Some("25P04"));
            drop(raw.detach());
            session_pool.close().await;
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// When a PostgreSQL `COMMIT` remains unconfirmed at the startup deadline
    /// (for example while PostgreSQL waits in `SyncRepWaitForLSN` for a
    /// synchronous standby after committing locally, where
    /// `transaction_timeout` does not fire), `settle_reconcile_tx` abandons
    /// the commit wait at the deadline, drops the connection cleanly without
    /// poisoning the pool, and omits the unconfirmed page from confirmed
    /// totals.
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn reconcile_until_abandons_unconfirmed_commit_at_deadline()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::str::FromStr;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        use std::time::Duration;

        let (pg, db_name) = fresh_pg("proxiima_spg_reconcile_unconfirmed_commit").await;
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owner = owner_fixture();
            seed_uncovered_heads(pool, &owner, 2).await?;

            let (_runtime_url, platform_url) =
                proxiima_pg_testkit::split_role_urls(&db_name).await?;
            let mut parsed = sqlx::postgres::PgConnectOptions::from_str(&platform_url)?;
            let pg_host = parsed.get_host().to_owned();
            let pg_port = parsed.get_port();

            let listener = TcpListener::bind("127.0.0.1:0")?;
            let proxy_addr = listener.local_addr()?;
            listener.set_nonblocking(true)?;

            let stall_commit = Arc::new(AtomicBool::new(false));
            let commit_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let release = Arc::new(AtomicBool::new(false));
            let shutdown = Arc::new(AtomicBool::new(false));
            let saw_stalled_commit = Arc::new(AtomicBool::new(false));

            let accept_stall = stall_commit.clone();
            let accept_commits = commit_count.clone();
            let accept_release = release.clone();
            let accept_shutdown = shutdown.clone();
            let accept_saw = saw_stalled_commit.clone();
            let upstream_addr = format!("{pg_host}:{pg_port}");
            let proxy_thread = std::thread::spawn(move || {
                let mut workers = Vec::new();
                while !accept_shutdown.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((client, _)) => {
                            let Ok(upstream) = TcpStream::connect(&upstream_addr) else {
                                break;
                            };
                            let _ = client.set_nodelay(true);
                            let _ = upstream.set_nodelay(true);
                            let _ = client.set_read_timeout(Some(Duration::from_millis(50)));
                            let _ = upstream.set_read_timeout(Some(Duration::from_millis(50)));
                            let hold = Arc::new(AtomicBool::new(false));
                            let (mut c_read, mut c_write) = match client.try_clone() {
                                Ok(dup) => (client, dup),
                                Err(_) => continue,
                            };
                            let (mut u_read, mut u_write) = match upstream.try_clone() {
                                Ok(dup) => (upstream, dup),
                                Err(_) => continue,
                            };
                            let c2u_stall = accept_stall.clone();
                            let c2u_commits = accept_commits.clone();
                            let c2u_hold = hold.clone();
                            let c2u_saw = accept_saw.clone();
                            let c2u_stop = accept_shutdown.clone();
                            workers.push(std::thread::spawn(move || {
                                let mut buf = [0_u8; 8192];
                                while !c2u_stop.load(Ordering::SeqCst) {
                                    match c_read.read(&mut buf) {
                                        Ok(0) => break,
                                        Ok(n) => {
                                            let chunk = &buf[..n];
                                            // Let tx 1 (reclaim) commit normally; stall tx 2
                                            // (reconcile_page) COMMIT after forwarding it so
                                            // PostgreSQL commits the enqueued jobs locally while
                                            // CommandComplete stays withheld (like SyncRepWaitForLSN).
                                            if c2u_stall.load(Ordering::SeqCst)
                                                && chunk.windows(7).any(|w| w == b"COMMIT\0")
                                                && c2u_commits.fetch_add(1, Ordering::SeqCst) == 1
                                            {
                                                c2u_hold.store(true, Ordering::SeqCst);
                                                c2u_saw.store(true, Ordering::SeqCst);
                                            }
                                            if u_write.write_all(chunk).is_err() {
                                                break;
                                            }
                                        }
                                        Err(e)
                                            if e.kind() == std::io::ErrorKind::WouldBlock
                                                || e.kind() == std::io::ErrorKind::TimedOut => {}
                                        Err(_) => break,
                                    }
                                }
                            }));
                            let u2c_hold = hold;
                            let u2c_release = accept_release.clone();
                            let u2c_stop = accept_shutdown.clone();
                            workers.push(std::thread::spawn(move || {
                                let mut buf = [0_u8; 8192];
                                while !u2c_stop.load(Ordering::SeqCst) {
                                    match u_read.read(&mut buf) {
                                        Ok(0) => break,
                                        Ok(n) => {
                                            // Check hold AFTER reading so a read that was
                                            // already blocked cannot leak CommandComplete.
                                            while u2c_hold.load(Ordering::SeqCst)
                                                && !u2c_release.load(Ordering::SeqCst)
                                                && !u2c_stop.load(Ordering::SeqCst)
                                            {
                                                std::thread::sleep(Duration::from_millis(10));
                                            }
                                            if u2c_stop.load(Ordering::SeqCst) {
                                                break;
                                            }
                                            if c_write.write_all(&buf[..n]).is_err() {
                                                break;
                                            }
                                        }
                                        Err(e)
                                            if e.kind() == std::io::ErrorKind::WouldBlock
                                                || e.kind() == std::io::ErrorKind::TimedOut => {}
                                        Err(_) => break,
                                    }
                                }
                            }));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
                for worker in workers {
                    let _ = worker.join();
                }
            });

            parsed = parsed.host("127.0.0.1").port(proxy_addr.port());
            // Use a single-connection pool so any leaked/occupied connection
            // left in background `return_to_pool` cleanup immediately blocks
            // the follow-up probe below.
            let proxy_pool = sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .acquire_timeout(Duration::from_secs(2))
                .connect_with(parsed)
                .await?;
            let proxy_platform =
                crate::PgPlatformScope::new(proxy_pool.clone(), &["proxiima_core"]).await?;

            // Arm the commit hold only after pool and platform scope initialized.
            stall_commit.store(true, Ordering::SeqCst);

            let (_tx, stop) = proxiima_core::storage_ports::ReconcileStop::channel();
            let stop = stop.with_deadline(tokio::time::Instant::now() + Duration::from_millis(250));
            let unsettled = proxiima_core::storage_ports::UnsettledBackends::default();
            let started = tokio::time::Instant::now();
            let outcome = tokio::time::timeout(
                Duration::from_secs(4),
                super::super::reconcile_embeddings_with_platform_until(
                    &proxy_pool,
                    &proxy_platform,
                    missing_only(100),
                    stale_claim_seconds(),
                    &stop.with_unsettled(unsettled.clone()),
                    &proxiima_core::storage_ports::ReconcileCursor::default(),
                ),
            )
            .await
            .expect("unconfirmed commit must stop at the 250ms deadline")?;
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "unconfirmed commit abandoned promptly at deadline: {:?}",
                started.elapsed()
            );
            assert!(
                saw_stalled_commit.load(Ordering::SeqCst),
                "proxy must have intercepted COMMIT"
            );
            assert_eq!(
                outcome,
                proxiima_core::ReconcileUntilOutcome::Unsettled(
                    proxiima_core::EmbeddingReconcileOutcome::default()
                ),
                "unconfirmed commit must surface UnsettledCommit so callers do not acknowledge quiescence"
            );
            // The pass left its backend to end: it is ended and seen gone.
            let [backend] = unsettled.pending()[..] else {
                panic!("one unconfirmed backend: {:?}", unsettled.pending());
            };
            assert_eq!(
                super::super::end_reconcile_backend(&pg.platform_scope_for_host(), &backend)
                    .await?,
                proxiima_core::storage_ports::ReconcileBackendProbe::Gone,
                "the unconfirmed backend is ended and gone"
            );

            // PostgreSQL actually committed locally before the withheld reply,
            // mirroring SyncRepWaitForLSN after local WAL commit.
            let committed_jobs: i64 =
                sqlx::query_scalar("SELECT count(*) FROM proxiima_core.embedding_jobs")
                    .fetch_one(pool)
                    .await?;
            assert_eq!(
                committed_jobs, 2,
                "local commit landed on PostgreSQL while reply stayed unconfirmed"
            );

            // Disarm the proxy and confirm the pool stays clean after dropping
            // the unconfirmed COMMIT connection.
            stall_commit.store(false, Ordering::SeqCst);
            release.store(true, Ordering::SeqCst);
            let probe: i32 = sqlx::query_scalar("SELECT 1")
                .fetch_one(&proxy_pool)
                .await?;
            assert_eq!(probe, 1);

            proxy_pool.close().await;
            shutdown.store(true, Ordering::SeqCst);
            let _ = proxy_thread.join();
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// A stalled/blackholed PostgreSQL socket during `BEGIN`, timeout setup, or
    /// the reconcile statement must still honor the client-side wall-clock
    /// deadline and synchronously detach the connection so even a 1-connection
    /// platform pool remains immediately usable afterward.
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn reconcile_until_discards_stalled_begin_and_query_on_single_slot_pool()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::str::FromStr;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        use std::time::Duration;

        for (stall_needle, is_owner_page) in [
            (b"BEGIN".as_slice(), false),
            (b"proxiima_core.live_memory".as_slice(), false),
            (b"proxiima_core.owners".as_slice(), true),
        ] {
            let (pg, db_name) = fresh_pg("proxiima_spg_reconcile_stalled_socket").await;
            let result: Result<(), Box<dyn std::error::Error>> = async {
                let pool = pg.pool_for_tests();
                let owner = owner_fixture();
                seed_uncovered_heads(pool, &owner, 2).await?;

                let (_runtime_url, platform_url) =
                    proxiima_pg_testkit::split_role_urls(&db_name).await?;
                let mut parsed = sqlx::postgres::PgConnectOptions::from_str(&platform_url)?;
                let pg_host = parsed.get_host().to_owned();
                let pg_port = parsed.get_port();

                let listener = TcpListener::bind("127.0.0.1:0")?;
                let proxy_addr = listener.local_addr()?;
                listener.set_nonblocking(true)?;

                let armed = Arc::new(AtomicBool::new(false));
                let release = Arc::new(AtomicBool::new(false));
                let shutdown = Arc::new(AtomicBool::new(false));
                let intercepted = Arc::new(AtomicBool::new(false));
                let needle = stall_needle.to_vec();

                let accept_armed = armed.clone();
                let accept_release = release.clone();
                let accept_shutdown = shutdown.clone();
                let accept_intercepted = intercepted.clone();
                let upstream_addr = format!("{pg_host}:{pg_port}");
                let proxy_thread = std::thread::spawn(move || {
                    let mut workers = Vec::new();
                    while !accept_shutdown.load(Ordering::SeqCst) {
                        match listener.accept() {
                            Ok((client, _)) => {
                                let Ok(upstream) = TcpStream::connect(&upstream_addr) else {
                                    break;
                                };
                                let _ = client.set_nodelay(true);
                                let _ = upstream.set_nodelay(true);
                                let _ = client.set_read_timeout(Some(Duration::from_millis(50)));
                                let _ = upstream.set_read_timeout(Some(Duration::from_millis(50)));
                                let hold = Arc::new(AtomicBool::new(false));
                                let (mut c_read, mut c_write) = match client.try_clone() {
                                    Ok(dup) => (client, dup),
                                    Err(_) => continue,
                                };
                                let (mut u_read, mut u_write) = match upstream.try_clone() {
                                    Ok(dup) => (upstream, dup),
                                    Err(_) => continue,
                                };
                                let c2u_armed = accept_armed.clone();
                                let c2u_hold = hold.clone();
                                let c2u_intercepted = accept_intercepted.clone();
                                let c2u_stop = accept_shutdown.clone();
                                let c2u_needle = needle.clone();
                                workers.push(std::thread::spawn(move || {
                                    let mut buf = [0_u8; 8192];
                                    while !c2u_stop.load(Ordering::SeqCst) {
                                        match c_read.read(&mut buf) {
                                            Ok(0) => break,
                                            Ok(n) => {
                                                let chunk = &buf[..n];
                                                if c2u_armed.load(Ordering::SeqCst)
                                                    && chunk
                                                        .windows(c2u_needle.len())
                                                        .any(|w| w == c2u_needle.as_slice())
                                                {
                                                    c2u_hold.store(true, Ordering::SeqCst);
                                                    c2u_intercepted.store(true, Ordering::SeqCst);
                                                }
                                                if u_write.write_all(chunk).is_err() {
                                                    break;
                                                }
                                            }
                                            Err(e)
                                                if e.kind() == std::io::ErrorKind::WouldBlock
                                                    || e.kind() == std::io::ErrorKind::TimedOut => {
                                            }
                                            Err(_) => break,
                                        }
                                    }
                                }));
                                let u2c_hold = hold;
                                let u2c_release = accept_release.clone();
                                let u2c_stop = accept_shutdown.clone();
                                workers.push(std::thread::spawn(move || {
                                    let mut buf = [0_u8; 8192];
                                    while !u2c_stop.load(Ordering::SeqCst) {
                                        match u_read.read(&mut buf) {
                                            Ok(0) => break,
                                            Ok(n) => {
                                                while u2c_hold.load(Ordering::SeqCst)
                                                    && !u2c_release.load(Ordering::SeqCst)
                                                    && !u2c_stop.load(Ordering::SeqCst)
                                                {
                                                    std::thread::sleep(Duration::from_millis(10));
                                                }
                                                if u2c_stop.load(Ordering::SeqCst) {
                                                    break;
                                                }
                                                if c_write.write_all(&buf[..n]).is_err() {
                                                    break;
                                                }
                                            }
                                            Err(e)
                                                if e.kind() == std::io::ErrorKind::WouldBlock
                                                    || e.kind() == std::io::ErrorKind::TimedOut => {
                                            }
                                            Err(_) => break,
                                        }
                                    }
                                }));
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                std::thread::sleep(Duration::from_millis(10));
                            }
                            Err(_) => break,
                        }
                    }
                    for worker in workers {
                        let _ = worker.join();
                    }
                });

                parsed = parsed.host("127.0.0.1").port(proxy_addr.port());
                let proxy_pool = sqlx::postgres::PgPoolOptions::new()
                    .max_connections(1)
                    .acquire_timeout(Duration::from_secs(2))
                    .connect_with(parsed)
                    .await?;
                let proxy_platform =
                    crate::PgPlatformScope::new(proxy_pool.clone(), &["proxiima_core"]).await?;

                armed.store(true, Ordering::SeqCst);
                let (_tx, stop) = proxiima_core::storage_ports::ReconcileStop::channel();
                let stop =
                    stop.with_deadline(tokio::time::Instant::now() + Duration::from_millis(250));
                let started = tokio::time::Instant::now();
                if is_owner_page {
                    let page = tokio::time::timeout(
                        Duration::from_secs(4),
                        super::super::embedding_owner_page_until(
                            &proxy_pool,
                            &proxy_platform,
                            None,
                            100,
                            &stop,
                        ),
                    )
                    .await
                    .expect("stalled owner-page socket must stop at the 250ms client deadline")?;
                    assert_eq!(
                        page,
                        proxiima_core::OwnerPageUntilOutcome::Unsettled,
                        "stalled owner-page query without confirmed abort must report Unsettled"
                    );
                } else {
                    let outcome = tokio::time::timeout(
                        Duration::from_secs(4),
                        super::super::reconcile_embeddings_with_platform_until(
                            &proxy_pool,
                            &proxy_platform,
                            missing_only(100),
                            stale_claim_seconds(),
                            &stop,
                            &proxiima_core::storage_ports::ReconcileCursor::default(),
                        ),
                    )
                    .await
                    .expect("stalled socket must stop at the 250ms client deadline")?;
                    assert_eq!(
                        outcome,
                        proxiima_core::ReconcileUntilOutcome::Unsettled(
                            proxiima_core::EmbeddingReconcileOutcome::default()
                        ),
                        "stalled phase without confirmed cleanup must report Unsettled"
                    );
                }
                assert!(
                    started.elapsed() < Duration::from_secs(2),
                    "stalled socket returned promptly: {:?}",
                    started.elapsed()
                );
                assert!(
                    intercepted.load(Ordering::SeqCst),
                    "proxy must have intercepted stalled phase"
                );

                // Disarm for new connections while keeping the old socket held:
                // because the stalled connection was detached synchronously,
                // slot 1 must already be free for a fresh connection.
                armed.store(false, Ordering::SeqCst);
                let probe: i32 = sqlx::query_scalar("SELECT 1")
                    .fetch_one(&proxy_pool)
                    .await?;
                assert_eq!(probe, 1);

                release.store(true, Ordering::SeqCst);
                proxy_pool.close().await;
                shutdown.store(true, Ordering::SeqCst);
                let _ = proxy_thread.join();
                Ok(())
            }
            .await;
            drop(pg);
            drop_db(&db_name).await?;
            result?;
        }
        Ok(())
    }

    /// If the TCP connection drops after PostgreSQL receives `COMMIT` (before
    /// the local deadline expires), the server-side commit outcome is still
    /// ambiguous and must be reported as `ReconcileUntilOutcome::UnsettledCommit`
    /// rather than an ordinary error that would let the worker acknowledge
    /// quiescence.
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn reconcile_until_reports_unsettled_commit_on_connection_drop_after_commit()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::io::{Read, Write};
        use std::net::{Shutdown, TcpListener, TcpStream};
        use std::str::FromStr;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };
        use std::time::Duration;

        let (pg, db_name) = fresh_pg("proxiima_spg_reconcile_commit_drop").await;
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owner = owner_fixture();
            seed_uncovered_heads(pool, &owner, 2).await?;

            let (_runtime_url, platform_url) =
                proxiima_pg_testkit::split_role_urls(&db_name).await?;
            let mut parsed = sqlx::postgres::PgConnectOptions::from_str(&platform_url)?;
            let pg_host = parsed.get_host().to_owned();
            let pg_port = parsed.get_port();

            let listener = TcpListener::bind("127.0.0.1:0")?;
            let proxy_addr = listener.local_addr()?;
            listener.set_nonblocking(true)?;

            let drop_commit = Arc::new(AtomicBool::new(false));
            let commit_count = Arc::new(AtomicUsize::new(0));
            let saw_dropped_commit = Arc::new(AtomicBool::new(false));
            let shutdown = Arc::new(AtomicBool::new(false));

            let accept_drop = drop_commit.clone();
            let accept_commits = commit_count.clone();
            let accept_saw = saw_dropped_commit.clone();
            let accept_shutdown = shutdown.clone();
            let upstream_addr = format!("{pg_host}:{pg_port}");
            let proxy_thread = std::thread::spawn(move || {
                let mut workers = Vec::new();
                while !accept_shutdown.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((client, _)) => {
                            let Ok(upstream) = TcpStream::connect(&upstream_addr) else {
                                break;
                            };
                            let _ = client.set_nodelay(true);
                            let _ = upstream.set_nodelay(true);
                            let _ = client.set_read_timeout(Some(Duration::from_millis(50)));
                            let _ = upstream.set_read_timeout(Some(Duration::from_millis(50)));
                            let killed = Arc::new(AtomicBool::new(false));
                            let (mut c_read, mut c_write) = match client.try_clone() {
                                Ok(dup) => (client, dup),
                                Err(_) => continue,
                            };
                            let (mut u_read, mut u_write) = match upstream.try_clone() {
                                Ok(dup) => (upstream, dup),
                                Err(_) => continue,
                            };
                            let c2u_drop = accept_drop.clone();
                            let c2u_commits = accept_commits.clone();
                            let c2u_saw = accept_saw.clone();
                            let c2u_killed = killed.clone();
                            let c2u_stop = accept_shutdown.clone();
                            workers.push(std::thread::spawn(move || {
                                let mut buf = [0_u8; 8192];
                                while !c2u_stop.load(Ordering::SeqCst) {
                                    match c_read.read(&mut buf) {
                                        Ok(0) => break,
                                        Ok(n) => {
                                            let chunk = &buf[..n];
                                            let kill_after = c2u_drop.load(Ordering::SeqCst)
                                                && chunk.windows(7).any(|w| w == b"COMMIT\0")
                                                && c2u_commits.fetch_add(1, Ordering::SeqCst) == 1;
                                            if kill_after {
                                                // Mark killed BEFORE forwarding so u2c cannot
                                                // relay CommandComplete back to the client.
                                                c2u_killed.store(true, Ordering::SeqCst);
                                                c2u_saw.store(true, Ordering::SeqCst);
                                            }
                                            if u_write.write_all(chunk).is_err() {
                                                break;
                                            }
                                            if kill_after {
                                                let _ = c_read.shutdown(Shutdown::Both);
                                                break;
                                            }
                                        }
                                        Err(e)
                                            if e.kind() == std::io::ErrorKind::WouldBlock
                                                || e.kind() == std::io::ErrorKind::TimedOut => {}
                                        Err(_) => break,
                                    }
                                }
                            }));
                            let u2c_killed = killed;
                            let u2c_stop = accept_shutdown.clone();
                            workers.push(std::thread::spawn(move || {
                                let mut buf = [0_u8; 8192];
                                while !u2c_stop.load(Ordering::SeqCst) {
                                    match u_read.read(&mut buf) {
                                        Ok(0) => break,
                                        Ok(n) => {
                                            if u2c_killed.load(Ordering::SeqCst) {
                                                let _ = c_write.shutdown(Shutdown::Both);
                                                break;
                                            }
                                            if c_write.write_all(&buf[..n]).is_err() {
                                                break;
                                            }
                                        }
                                        Err(e)
                                            if e.kind() == std::io::ErrorKind::WouldBlock
                                                || e.kind() == std::io::ErrorKind::TimedOut => {}
                                        Err(_) => break,
                                    }
                                }
                            }));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
                for worker in workers {
                    let _ = worker.join();
                }
            });

            parsed = parsed.host("127.0.0.1").port(proxy_addr.port());
            let proxy_pool = sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .acquire_timeout(Duration::from_secs(2))
                .connect_with(parsed)
                .await?;
            let proxy_platform =
                crate::PgPlatformScope::new(proxy_pool.clone(), &["proxiima_core"]).await?;

            drop_commit.store(true, Ordering::SeqCst);
            let (_tx, stop) = proxiima_core::storage_ports::ReconcileStop::channel();
            // Long deadline (10s) so the transport drop happens WELL before deadline expiry.
            let stop = stop.with_deadline(tokio::time::Instant::now() + Duration::from_secs(10));
            let outcome = super::super::reconcile_embeddings_with_platform_until(
                &proxy_pool,
                &proxy_platform,
                missing_only(100),
                stale_claim_seconds(),
                &stop,
                &proxiima_core::storage_ports::ReconcileCursor::default(),
            )
            .await?;
            assert!(
                saw_dropped_commit.load(Ordering::SeqCst),
                "proxy must have dropped the client socket after forwarding COMMIT"
            );
            assert_eq!(
                outcome,
                proxiima_core::ReconcileUntilOutcome::Unsettled(
                    proxiima_core::EmbeddingReconcileOutcome::default()
                ),
                "transport error after COMMIT must report UnsettledCommit even before deadline"
            );

            drop_commit.store(false, Ordering::SeqCst);
            proxy_pool.close().await;
            shutdown.store(true, Ordering::SeqCst);
            let _ = proxy_thread.join();
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// A slow reconcile transaction holding the maintenance lease row lock past
    /// the lease TTL must refresh `expires_at` right before committing so the
    /// blocked background renewer and the next page keep the lease alive.
    #[tokio::test]
    async fn reconcile_with_lease_refreshes_expiry_before_releasing_row_lock()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::time::Duration;

        let (pg, db_name) = fresh_pg("proxiima_spg_reconcile_lease_refresh").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owner = owner_fixture();
            seed_uncovered_heads(pool, &owner, 1).await?;

            // Pause the reconcile INSERT for 350ms, exceeding the 200ms lease TTL.
            sqlx::raw_sql(
                "CREATE FUNCTION public.slow_reconcile_insert() RETURNS trigger
                 LANGUAGE plpgsql AS $$
                 BEGIN
                     PERFORM pg_sleep(0.35);
                     RETURN NULL;
                 END $$;
                 CREATE TRIGGER slow_reconcile_insert_trig
                 AFTER INSERT ON proxiima_core.embedding_jobs
                 FOR EACH STATEMENT
                 EXECUTE FUNCTION public.slow_reconcile_insert();",
            )
            .execute(pool)
            .await?;

            let lease =
                crate::maintenance_lease::MaintenanceLease::try_acquire_with_timing_for_tests(
                    &platform,
                    crate::maintenance_lease::LeaseName::Embedding,
                    Duration::from_millis(200),
                    Duration::from_millis(80),
                )
                .await?
                .expect("acquired short-TTL lease");

            let outcome = super::super::reconcile_embeddings_with_lease(
                pool,
                &platform,
                missing_only(100),
                stale_claim_seconds(),
                &lease,
            )
            .await?;
            assert_eq!(outcome.enqueued, 1);
            // Lease must still be valid immediately after the slow page commits
            // (neither self-expired nor lost by the blocked background renewer).
            lease.renew().await.expect(
                "lease must remain live after slow reconcile page refreshes expiry before COMMIT",
            );
            lease.release().await?;
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// When the background renewer starts its renewal transaction *after* the
    /// last committed `expires_at` has passed while a slow reconcile page still
    /// holds the lease row lock, `renew_on_connection` must lock the row by
    /// `(name, holder)` before checking `expires_at` so it waits for the
    /// in-flight page's refresh instead of falsely latching the lease as lost.
    #[tokio::test]
    async fn reconcile_with_lease_keeps_lease_when_renewer_starts_after_committed_expiry()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::time::Duration;

        let (pg, db_name) = fresh_pg("proxiima_spg_reconcile_lease_late_renew").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owner = owner_fixture();
            seed_uncovered_heads(pool, &owner, 2).await?;

            // Pause only the first reconcile INSERT for 500ms (> 200ms TTL and
            // > 300ms renew_every) so the renewer wakes up AFTER the committed
            // expiry while page 1 still holds the lease row lock.
            sqlx::raw_sql(
                "CREATE TABLE public.slow_once_marker (fired boolean NOT NULL);
                 GRANT SELECT, INSERT ON public.slow_once_marker TO PUBLIC;
                 CREATE FUNCTION public.slow_first_reconcile_insert() RETURNS trigger
                 LANGUAGE plpgsql AS $$
                 BEGIN
                     IF NOT EXISTS (SELECT 1 FROM public.slow_once_marker) THEN
                         INSERT INTO public.slow_once_marker VALUES (true);
                         PERFORM pg_sleep(0.5);
                     END IF;
                     RETURN NULL;
                 END $$;
                 CREATE TRIGGER slow_first_reconcile_insert_trig
                 AFTER INSERT ON proxiima_core.embedding_jobs
                 FOR EACH STATEMENT
                 EXECUTE FUNCTION public.slow_first_reconcile_insert();",
            )
            .execute(pool)
            .await?;

            // `renew_every = 300ms > ttl = 200ms` guarantees the renewer's
            // first tick begins after the initial committed `expires_at`.
            let lease =
                crate::maintenance_lease::MaintenanceLease::try_acquire_with_timing_for_tests(
                    &platform,
                    crate::maintenance_lease::LeaseName::Embedding,
                    Duration::from_millis(200),
                    Duration::from_millis(300),
                )
                .await?
                .expect("acquired short-TTL lease");

            // Page 1 holds the row lock past both ttl (200ms) and renew_every (300ms),
            // then refreshes `expires_at` before committing.
            let first = super::super::reconcile_embeddings_with_lease(
                pool,
                &platform,
                missing_only(1),
                stale_claim_seconds(),
                &lease,
            )
            .await?;
            assert_eq!(first.enqueued, 1);

            // Give the blocked renewer (which started at ~300ms) a moment to
            // complete after page 1 releases its lock; it must NOT latch `lost`.
            tokio::time::sleep(Duration::from_millis(80)).await;

            // Page 2 and an explicit renew must both succeed on the same lease.
            let second = super::super::reconcile_embeddings_with_lease(
                pool,
                &platform,
                missing_only(10),
                stale_claim_seconds(),
                &lease,
            )
            .await?;
            assert_eq!(second.enqueued, 1);
            lease.renew().await.expect(
                "renewer started after committed expiry must wait for the row lock and keep the lease",
            );
            lease.release().await?;
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// While a maintenance transaction holds `FOR UPDATE` on the lease row,
    /// competing `try_acquire` calls must return `Ok(None)` immediately (busy)
    /// without blocking until the transaction finishes; once an expired row is
    /// unlocked, takeover computes a fresh `expires_at` under the row lock.
    #[tokio::test]
    async fn maintenance_lease_returns_busy_on_lock_contention_and_takes_over_after_unlock()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::time::Duration;

        let (pg, db_name) = fresh_pg("proxiima_spg_lease_nowait_contention").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let ttl = Duration::from_millis(200);
            // Holder 1 takes a 200ms lease with no background renewal.
            let lease1 =
                crate::maintenance_lease::MaintenanceLease::try_acquire_with_timing_for_tests(
                    &platform,
                    crate::maintenance_lease::LeaseName::Embedding,
                    ttl,
                    Duration::from_secs(60),
                )
                .await?
                .expect("holder 1 acquired lease");

            // Simulate an open reconcile transaction holding FOR UPDATE on the
            // lease row (both while live and after the 200ms TTL passes).
            let mut lock_tx = platform.begin().await?;
            sqlx::query(
                "SELECT 1 FROM proxiima_core.maintenance_lease WHERE name = 'embedding' FOR UPDATE",
            )
            .fetch_one(lock_tx.as_mut())
            .await?;

            // Competing acquisition must return busy (`Ok(None)`) while
            // `lock_tx` is still held: it returns before `lock_tx` ends, so it
            // did not wait for it. The timeout is only a hang guard.
            let busy_while_live = tokio::time::timeout(
                Duration::from_secs(1),
                crate::maintenance_lease::MaintenanceLease::try_acquire_with_timing_for_tests(
                    &platform,
                    crate::maintenance_lease::LeaseName::Embedding,
                    ttl,
                    Duration::from_secs(60),
                ),
            )
            .await
            .expect("competing acquire must not block behind open transaction")?;
            assert!(busy_while_live.is_none());

            // Even after the committed expiry passes, holding the row lock
            // still causes contenders to skip immediately instead of blocking.
            tokio::time::sleep(Duration::from_millis(250)).await;
            let busy_past_ttl = tokio::time::timeout(
                Duration::from_secs(1),
                crate::maintenance_lease::MaintenanceLease::try_acquire_with_timing_for_tests(
                    &platform,
                    crate::maintenance_lease::LeaseName::Embedding,
                    ttl,
                    Duration::from_secs(60),
                ),
            )
            .await
            .expect("competing acquire past TTL must still return busy while row lock is held")?;
            assert!(busy_past_ttl.is_none());

            // Once `lock_tx` rolls back and releases the expired row lock, a
            // contender takes over cleanly with a fresh TTL.
            lock_tx.rollback().await?;
            let lease2 =
                crate::maintenance_lease::MaintenanceLease::try_acquire_with_timing_for_tests(
                    &platform,
                    crate::maintenance_lease::LeaseName::Embedding,
                    ttl,
                    Duration::from_secs(60),
                )
                .await?
                .expect("contender took over unlocked expired lease");

            let contender3 =
                crate::maintenance_lease::MaintenanceLease::try_acquire_with_timing_for_tests(
                    &platform,
                    crate::maintenance_lease::LeaseName::Embedding,
                    Duration::from_secs(5),
                    Duration::from_secs(60),
                )
                .await?;
            assert!(
                contender3.is_none(),
                "contender 3 must not steal freshly taken lease2"
            );
            lease2
                .renew()
                .await
                .expect("taken-over lease2 must have a fresh TTL");

            lease2.release().await?;
            drop(lease1);
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// Both `sweep_orphan_embedding_rows_with_lock` and single-space
    /// `reconcile_embeddings_with_lock` must fence their write transactions on
    /// the held maintenance lease and refuse to delete orphans or enqueue jobs
    /// once another holder has taken over.
    #[tokio::test]
    async fn maintenance_lease_fences_orphan_sweep_and_single_model_reconcile()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_lease_fences_sweep_and_single").await;
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owner = owner_fixture();
            seed_uncovered_heads(pool, &owner, 1).await?;

            // Insert an orphan embedding_jobs row referencing a nonexistent entity.
            let orphan_entity = Uuid::now_v7();
            sqlx::query(
                "INSERT INTO proxiima_core.embedding_jobs
                     (entity_id, model_id, dim, owner_id, status)
                 VALUES ($1, 'orphan-model', 768, $2, 'pending')",
            )
            .bind(orphan_entity)
            .bind(owner.into_inner())
            .execute(pool)
            .await?;

            let lock1 = pg
                .try_embedding_maintenance_lock()
                .await?
                .expect("holder 1 acquired lease");

            // Expire holder 1's lease and let holder 2 take over.
            sqlx::query(
                "UPDATE proxiima_core.maintenance_lease
                    SET expires_at = clock_timestamp() - interval '1 second'
                  WHERE name = 'embedding'",
            )
            .execute(pool)
            .await?;
            let lock2 = pg
                .try_embedding_maintenance_lock()
                .await?
                .expect("holder 2 took over expired lease");

            // Holder 1's fenced orphan sweep must fail without deleting the orphan row.
            let sweep_err = pg
                .sweep_orphan_embedding_rows_with_lock(&lock1)
                .await
                .expect_err("lost lease must fence orphan sweep");
            assert!(
                matches!(sweep_err, StorageError::Unavailable(_)),
                "expected Unavailable, got {sweep_err:?}"
            );
            let orphan_still_present: i64 = sqlx::query_scalar(
                "SELECT count(*)::bigint FROM proxiima_core.embedding_jobs WHERE entity_id = $1",
            )
            .bind(orphan_entity)
            .fetch_one(pool)
            .await?;
            assert_eq!(
                orphan_still_present, 1,
                "unfenced sweep must not delete orphan"
            );

            // Holder 1's fenced single-model reconcile must fail without enqueuing jobs.
            let reconcile_err = pg
                .reconcile_embeddings_with_lock(missing_only(100), &lock1)
                .await
                .expect_err("lost lease must fence single-model reconcile");
            assert!(
                matches!(reconcile_err, StorageError::Unavailable(_)),
                "expected Unavailable, got {reconcile_err:?}"
            );
            let total_jobs: i64 =
                sqlx::query_scalar("SELECT count(*)::bigint FROM proxiima_core.embedding_jobs")
                    .fetch_one(pool)
                    .await?;
            assert_eq!(total_jobs, 1, "lost lease must not enqueue new jobs");

            // Holder 2 succeeds on both fenced operations.
            let swept = pg.sweep_orphan_embedding_rows_with_lock(&lock2).await?;
            assert_eq!(swept.jobs_deleted, 1);
            let reconciled = pg
                .reconcile_embeddings_with_lock(missing_only(100), &lock2)
                .await?;
            assert_eq!(reconciled.enqueued, 1);

            lock2.release().await?;
            drop(lock1);
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// When a reconcile write fails and PostgreSQL never confirms `ROLLBACK`
    /// (here the TCP proxy drops the client socket upon seeing `ROLLBACK`),
    /// `reconcile_embeddings_with_platform_until` must return `Unsettled`
    /// rather than an ordinary error that would let startup proceed to drain or
    /// acknowledge quiescence while the transaction may still hold locks.
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn reconcile_until_reports_unsettled_when_rollback_after_error_is_unconfirmed()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::io::{Read, Write};
        use std::net::{Shutdown, TcpListener, TcpStream};
        use std::str::FromStr;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        use std::time::Duration;

        let (pg, db_name) = fresh_pg("proxiima_spg_reconcile_rollback_drop").await;
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owner = owner_fixture();
            seed_uncovered_heads(pool, &owner, 1).await?;

            sqlx::raw_sql(
                "CREATE FUNCTION public.fail_reconcile_insert() RETURNS trigger
                 LANGUAGE plpgsql AS $$
                 BEGIN
                     RAISE EXCEPTION 'simulated reconcile insert failure';
                 END $$;
                 CREATE TRIGGER fail_reconcile_insert_trig
                 BEFORE INSERT ON proxiima_core.embedding_jobs
                 FOR EACH STATEMENT
                 EXECUTE FUNCTION public.fail_reconcile_insert();",
            )
            .execute(pool)
            .await?;

            let (_runtime_url, platform_url) =
                proxiima_pg_testkit::split_role_urls(&db_name).await?;
            let mut parsed = sqlx::postgres::PgConnectOptions::from_str(&platform_url)?;
            let pg_host = parsed.get_host().to_owned();
            let pg_port = parsed.get_port();

            let listener = TcpListener::bind("127.0.0.1:0")?;
            let proxy_addr = listener.local_addr()?;
            listener.set_nonblocking(true)?;

            let drop_rollback = Arc::new(AtomicBool::new(false));
            let saw_dropped_rollback = Arc::new(AtomicBool::new(false));
            let shutdown = Arc::new(AtomicBool::new(false));

            let accept_drop = drop_rollback.clone();
            let accept_saw = saw_dropped_rollback.clone();
            let accept_shutdown = shutdown.clone();
            let upstream_addr = format!("{pg_host}:{pg_port}");
            let proxy_thread = std::thread::spawn(move || {
                let mut workers = Vec::new();
                while !accept_shutdown.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((client, _)) => {
                            let Ok(upstream) = TcpStream::connect(&upstream_addr) else {
                                break;
                            };
                            let _ = client.set_nodelay(true);
                            let _ = upstream.set_nodelay(true);
                            let _ = client.set_read_timeout(Some(Duration::from_millis(50)));
                            let _ = upstream.set_read_timeout(Some(Duration::from_millis(50)));
                            let killed = Arc::new(AtomicBool::new(false));
                            let (mut c_read, mut c_write) = match client.try_clone() {
                                Ok(dup) => (client, dup),
                                Err(_) => continue,
                            };
                            let (mut u_read, mut u_write) = match upstream.try_clone() {
                                Ok(dup) => (upstream, dup),
                                Err(_) => continue,
                            };
                            let c2u_drop = accept_drop.clone();
                            let c2u_saw = accept_saw.clone();
                            let c2u_killed = killed.clone();
                            let c2u_stop = accept_shutdown.clone();
                            workers.push(std::thread::spawn(move || {
                                let mut buf = [0_u8; 8192];
                                while !c2u_stop.load(Ordering::SeqCst) {
                                    match c_read.read(&mut buf) {
                                        Ok(0) => break,
                                        Ok(n) => {
                                            let chunk = &buf[..n];
                                            if c2u_drop.load(Ordering::SeqCst)
                                                && chunk.windows(8).any(|w| w == b"ROLLBACK")
                                            {
                                                c2u_killed.store(true, Ordering::SeqCst);
                                                c2u_saw.store(true, Ordering::SeqCst);
                                                let _ = c_read.shutdown(Shutdown::Both);
                                                let _ = u_write.shutdown(Shutdown::Both);
                                                break;
                                            }
                                            if u_write.write_all(chunk).is_err() {
                                                break;
                                            }
                                        }
                                        Err(e)
                                            if e.kind() == std::io::ErrorKind::WouldBlock
                                                || e.kind() == std::io::ErrorKind::TimedOut => {}
                                        Err(_) => break,
                                    }
                                }
                            }));
                            let u2c_killed = killed;
                            let u2c_stop = accept_shutdown.clone();
                            workers.push(std::thread::spawn(move || {
                                let mut buf = [0_u8; 8192];
                                while !u2c_stop.load(Ordering::SeqCst) {
                                    match u_read.read(&mut buf) {
                                        Ok(0) => break,
                                        Ok(n) => {
                                            if u2c_killed.load(Ordering::SeqCst) {
                                                let _ = c_write.shutdown(Shutdown::Both);
                                                break;
                                            }
                                            if c_write.write_all(&buf[..n]).is_err() {
                                                break;
                                            }
                                        }
                                        Err(e)
                                            if e.kind() == std::io::ErrorKind::WouldBlock
                                                || e.kind() == std::io::ErrorKind::TimedOut => {}
                                        Err(_) => break,
                                    }
                                }
                            }));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
                for worker in workers {
                    let _ = worker.join();
                }
            });

            parsed = parsed.host("127.0.0.1").port(proxy_addr.port());
            let proxy_pool = sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .acquire_timeout(Duration::from_secs(2))
                .connect_with(parsed)
                .await?;
            let proxy_platform =
                crate::PgPlatformScope::new(proxy_pool.clone(), &["proxiima_core"]).await?;

            drop_rollback.store(true, Ordering::SeqCst);
            let (_tx, stop) = proxiima_core::storage_ports::ReconcileStop::channel();
            let stop = stop.with_deadline(tokio::time::Instant::now() + Duration::from_secs(10));
            let outcome = super::super::reconcile_embeddings_with_platform_until(
                &proxy_pool,
                &proxy_platform,
                missing_only(100),
                stale_claim_seconds(),
                &stop,
                &proxiima_core::storage_ports::ReconcileCursor::default(),
            )
            .await?;
            assert!(
                saw_dropped_rollback.load(Ordering::SeqCst),
                "proxy must have intercepted and dropped ROLLBACK after the write error"
            );
            assert_eq!(
                outcome,
                proxiima_core::ReconcileUntilOutcome::Unsettled(
                    proxiima_core::EmbeddingReconcileOutcome::default()
                ),
                "unconfirmed ROLLBACK after a write error must report Unsettled"
            );

            drop_rollback.store(false, Ordering::SeqCst);
            proxy_pool.close().await;
            shutdown.store(true, Ordering::SeqCst);
            let _ = proxy_thread.join();
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// Even when `SELECT owner_id FROM proxiima_core.owners` returns normally,
    /// an unconfirmed `ROLLBACK` must report `OwnerPageUntilOutcome::Unsettled`
    /// rather than `Settled`, so startup reconciliation never acknowledges
    /// quiescence while PostgreSQL may still hold the page transaction's locks.
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn owner_page_until_reports_unsettled_when_rollback_is_unconfirmed()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::io::{Read, Write};
        use std::net::{Shutdown, TcpListener, TcpStream};
        use std::str::FromStr;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        use std::time::Duration;

        let (pg, db_name) = fresh_pg("proxiima_spg_owner_page_rollback_drop").await;
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owner = owner_fixture();
            seed_uncovered_heads(pool, &owner, 1).await?;

            let (_runtime_url, platform_url) =
                proxiima_pg_testkit::split_role_urls(&db_name).await?;
            let mut parsed = sqlx::postgres::PgConnectOptions::from_str(&platform_url)?;
            let pg_host = parsed.get_host().to_owned();
            let pg_port = parsed.get_port();

            let listener = TcpListener::bind("127.0.0.1:0")?;
            let proxy_addr = listener.local_addr()?;
            listener.set_nonblocking(true)?;

            let drop_rollback = Arc::new(AtomicBool::new(false));
            let saw_dropped_rollback = Arc::new(AtomicBool::new(false));
            let shutdown = Arc::new(AtomicBool::new(false));

            let accept_drop = drop_rollback.clone();
            let accept_saw = saw_dropped_rollback.clone();
            let accept_shutdown = shutdown.clone();
            let upstream_addr = format!("{pg_host}:{pg_port}");
            let proxy_thread = std::thread::spawn(move || {
                let mut workers = Vec::new();
                while !accept_shutdown.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((client, _)) => {
                            let Ok(upstream) = TcpStream::connect(&upstream_addr) else {
                                break;
                            };
                            let _ = client.set_nodelay(true);
                            let _ = upstream.set_nodelay(true);
                            let _ = client.set_read_timeout(Some(Duration::from_millis(50)));
                            let _ = upstream.set_read_timeout(Some(Duration::from_millis(50)));
                            let killed = Arc::new(AtomicBool::new(false));
                            let (mut c_read, mut c_write) = match client.try_clone() {
                                Ok(dup) => (client, dup),
                                Err(_) => continue,
                            };
                            let (mut u_read, mut u_write) = match upstream.try_clone() {
                                Ok(dup) => (upstream, dup),
                                Err(_) => continue,
                            };
                            let c2u_drop = accept_drop.clone();
                            let c2u_saw = accept_saw.clone();
                            let c2u_killed = killed.clone();
                            let c2u_stop = accept_shutdown.clone();
                            workers.push(std::thread::spawn(move || {
                                let mut buf = [0_u8; 8192];
                                while !c2u_stop.load(Ordering::SeqCst) {
                                    match c_read.read(&mut buf) {
                                        Ok(0) => break,
                                        Ok(n) => {
                                            let chunk = &buf[..n];
                                            if c2u_drop.load(Ordering::SeqCst)
                                                && chunk.windows(8).any(|w| w == b"ROLLBACK")
                                            {
                                                c2u_killed.store(true, Ordering::SeqCst);
                                                c2u_saw.store(true, Ordering::SeqCst);
                                                let _ = c_read.shutdown(Shutdown::Both);
                                                let _ = u_write.shutdown(Shutdown::Both);
                                                break;
                                            }
                                            if u_write.write_all(chunk).is_err() {
                                                break;
                                            }
                                        }
                                        Err(e)
                                            if e.kind() == std::io::ErrorKind::WouldBlock
                                                || e.kind() == std::io::ErrorKind::TimedOut => {}
                                        Err(_) => break,
                                    }
                                }
                            }));
                            let u2c_killed = killed;
                            let u2c_stop = accept_shutdown.clone();
                            workers.push(std::thread::spawn(move || {
                                let mut buf = [0_u8; 8192];
                                while !u2c_stop.load(Ordering::SeqCst) {
                                    match u_read.read(&mut buf) {
                                        Ok(0) => break,
                                        Ok(n) => {
                                            if u2c_killed.load(Ordering::SeqCst) {
                                                let _ = c_write.shutdown(Shutdown::Both);
                                                break;
                                            }
                                            if c_write.write_all(&buf[..n]).is_err() {
                                                break;
                                            }
                                        }
                                        Err(e)
                                            if e.kind() == std::io::ErrorKind::WouldBlock
                                                || e.kind() == std::io::ErrorKind::TimedOut => {}
                                        Err(_) => break,
                                    }
                                }
                            }));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
                for worker in workers {
                    let _ = worker.join();
                }
            });

            parsed = parsed.host("127.0.0.1").port(proxy_addr.port());
            let proxy_pool = sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .acquire_timeout(Duration::from_secs(2))
                .connect_with(parsed)
                .await?;
            let proxy_platform =
                crate::PgPlatformScope::new(proxy_pool.clone(), &["proxiima_core"]).await?;

            drop_rollback.store(true, Ordering::SeqCst);
            let (_tx, stop) = proxiima_core::storage_ports::ReconcileStop::channel();
            let stop = stop.with_deadline(tokio::time::Instant::now() + Duration::from_secs(10));
            let outcome = super::super::embedding_owner_page_until(
                &proxy_pool,
                &proxy_platform,
                None,
                100,
                &stop,
            )
            .await?;
            assert!(
                saw_dropped_rollback.load(Ordering::SeqCst),
                "proxy must have intercepted and dropped ROLLBACK after the owner-page SELECT"
            );
            assert_eq!(
                outcome,
                proxiima_core::OwnerPageUntilOutcome::Unsettled,
                "unconfirmed ROLLBACK after owner-page SELECT must report Unsettled"
            );

            drop_rollback.store(false, Ordering::SeqCst);
            proxy_pool.close().await;
            shutdown.store(true, Ordering::SeqCst);
            let _ = proxy_thread.join();
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// Explicit stop/quiesce arriving while a healthy owner-page `SELECT` is
    /// pending must let the read finish within the bounded cleanup grace and
    /// confirm `ROLLBACK`, returning `Settled(vec![])` so the embedding worker
    /// parks quiescent and remains resumable instead of exiting `Stopped`.
    #[tokio::test]
    async fn owner_page_until_settles_healthy_read_when_stopped_mid_query()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::time::Duration;

        let (pg, db_name) = fresh_pg("proxiima_spg_owner_page_stop_settle").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owner = owner_fixture();
            seed_uncovered_heads(pool, &owner, 1).await?;

            // Briefly block `SELECT ... FROM proxiima_core.owners` so explicit
            // stop arrives while the query is genuinely in flight on PostgreSQL.
            let mut lock_tx = pool.begin().await?;
            sqlx::raw_sql("LOCK TABLE proxiima_core.owners IN ACCESS EXCLUSIVE MODE")
                .execute(lock_tx.as_mut())
                .await?;

            let (stop_tx, stop) = proxiima_core::storage_ports::ReconcileStop::channel();
            let stop = stop.with_deadline(tokio::time::Instant::now() + Duration::from_secs(30));
            let pool_c = pool.clone();
            let platform_c = platform.clone();
            let page_task = tokio::spawn(async move {
                super::super::embedding_owner_page_until(&pool_c, &platform_c, None, 100, &stop)
                    .await
            });

            // Wait until the SELECT is queued behind our table lock.
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let waiting: i64 = sqlx::query_scalar(
                        "SELECT count(*)::bigint
                           FROM pg_stat_activity
                          WHERE datname = current_database()
                            AND wait_event_type = 'Lock'
                            AND query LIKE '%FROM proxiima_core.owners%'",
                    )
                    .fetch_one(pool)
                    .await
                    .unwrap_or(0);
                    if waiting > 0 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("owner-page SELECT entered lock wait");

            // Quiesce arrives while the read is pending, then the lock clears
            // well inside the bounded cleanup grace.
            stop_tx.stop();
            tokio::time::sleep(Duration::from_millis(50)).await;
            lock_tx.rollback().await?;

            let outcome = tokio::time::timeout(Duration::from_secs(5), page_task)
                .await
                .expect("owner-page finishes within cleanup grace")??;
            assert_eq!(
                outcome,
                proxiima_core::OwnerPageUntilOutcome::Stopped,
                "healthy read stopped mid-query must confirm ROLLBACK and return Stopped"
            );
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// Even with `deadline = None`, explicit `stop` must interrupt a stalled
    /// `BEGIN` in `begin_platform_tx_until`, free the single pool slot
    /// immediately, and propagate `ReconcileUntilOutcome::Unsettled`.
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn reconcile_until_stops_stalled_begin_without_deadline_and_reports_unsettled()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::str::FromStr;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        use std::time::Duration;

        let (pg, db_name) = fresh_pg("proxiima_spg_reconcile_stop_begin").await;
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owner = owner_fixture();
            seed_uncovered_heads(pool, &owner, 1).await?;

            let (_runtime_url, platform_url) =
                proxiima_pg_testkit::split_role_urls(&db_name).await?;
            let mut parsed = sqlx::postgres::PgConnectOptions::from_str(&platform_url)?;
            let pg_host = parsed.get_host().to_owned();
            let pg_port = parsed.get_port();

            let listener = TcpListener::bind("127.0.0.1:0")?;
            let proxy_addr = listener.local_addr()?;
            listener.set_nonblocking(true)?;

            let armed = Arc::new(AtomicBool::new(false));
            let intercepted = Arc::new(AtomicBool::new(false));
            let release = Arc::new(AtomicBool::new(false));
            let shutdown = Arc::new(AtomicBool::new(false));

            let accept_armed = armed.clone();
            let accept_intercepted = intercepted.clone();
            let accept_release = release.clone();
            let accept_shutdown = shutdown.clone();
            let upstream_addr = format!("{pg_host}:{pg_port}");
            let proxy_thread = std::thread::spawn(move || {
                let mut workers = Vec::new();
                while !accept_shutdown.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((client, _)) => {
                            let Ok(upstream) = TcpStream::connect(&upstream_addr) else {
                                break;
                            };
                            let _ = client.set_nodelay(true);
                            let _ = upstream.set_nodelay(true);
                            let _ = client.set_read_timeout(Some(Duration::from_millis(50)));
                            let _ = upstream.set_read_timeout(Some(Duration::from_millis(50)));
                            let (mut c_read, mut c_write) = match client.try_clone() {
                                Ok(dup) => (client, dup),
                                Err(_) => continue,
                            };
                            let (mut u_read, mut u_write) = match upstream.try_clone() {
                                Ok(dup) => (upstream, dup),
                                Err(_) => continue,
                            };
                            let c2u_armed = accept_armed.clone();
                            let c2u_intercepted = accept_intercepted.clone();
                            let c2u_release = accept_release.clone();
                            let c2u_stop = accept_shutdown.clone();
                            workers.push(std::thread::spawn(move || {
                                let mut buf = [0_u8; 8192];
                                while !c2u_stop.load(Ordering::SeqCst) {
                                    match c_read.read(&mut buf) {
                                        Ok(0) => break,
                                        Ok(n) => {
                                            let chunk = &buf[..n];
                                            if c2u_armed.load(Ordering::SeqCst)
                                                && chunk.windows(5).any(|w| w == b"BEGIN")
                                            {
                                                c2u_intercepted.store(true, Ordering::SeqCst);
                                                while !c2u_release.load(Ordering::SeqCst)
                                                    && !c2u_stop.load(Ordering::SeqCst)
                                                {
                                                    std::thread::sleep(Duration::from_millis(10));
                                                }
                                                break;
                                            }
                                            if u_write.write_all(chunk).is_err() {
                                                break;
                                            }
                                        }
                                        Err(e)
                                            if e.kind() == std::io::ErrorKind::WouldBlock
                                                || e.kind() == std::io::ErrorKind::TimedOut => {}
                                        Err(_) => break,
                                    }
                                }
                            }));
                            let u2c_stop = accept_shutdown.clone();
                            workers.push(std::thread::spawn(move || {
                                let mut buf = [0_u8; 8192];
                                while !u2c_stop.load(Ordering::SeqCst) {
                                    match u_read.read(&mut buf) {
                                        Ok(0) => break,
                                        Ok(n) => {
                                            if c_write.write_all(&buf[..n]).is_err() {
                                                break;
                                            }
                                        }
                                        Err(e)
                                            if e.kind() == std::io::ErrorKind::WouldBlock
                                                || e.kind() == std::io::ErrorKind::TimedOut => {}
                                        Err(_) => break,
                                    }
                                }
                            }));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
                for worker in workers {
                    let _ = worker.join();
                }
            });

            parsed = parsed.host("127.0.0.1").port(proxy_addr.port());
            let proxy_pool = sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .acquire_timeout(Duration::from_secs(2))
                .connect_with(parsed)
                .await?;
            let proxy_platform =
                crate::PgPlatformScope::new(proxy_pool.clone(), &["proxiima_core"]).await?;

            armed.store(true, Ordering::SeqCst);
            // Explicitly NO deadline attached (`deadline = None`).
            let (stop_tx, stop) = proxiima_core::storage_ports::ReconcileStop::channel();
            let pool_c = proxy_pool.clone();
            let platform_c = proxy_platform.clone();
            let task = tokio::spawn(async move {
                super::super::reconcile_embeddings_with_platform_until(
                    &pool_c,
                    &platform_c,
                    missing_only(100),
                    stale_claim_seconds(),
                    &stop,
                    &proxiima_core::storage_ports::ReconcileCursor::default(),
                )
                .await
            });
            tokio::time::timeout(Duration::from_secs(5), async {
                while !intercepted.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("proxy intercepted stalled BEGIN");

            stop_tx.stop();
            let outcome = tokio::time::timeout(Duration::from_secs(4), task)
                .await
                .expect("explicit stop without deadline must interrupt stalled BEGIN")??;
            assert_eq!(
                outcome,
                proxiima_core::ReconcileUntilOutcome::Unsettled(
                    proxiima_core::EmbeddingReconcileOutcome::default()
                ),
                "stalled BEGIN interrupted by stop without confirmed cleanup must report Unsettled"
            );

            armed.store(false, Ordering::SeqCst);
            let probe: i32 = sqlx::query_scalar("SELECT 1")
                .fetch_one(&proxy_pool)
                .await?;
            assert_eq!(probe, 1);

            release.store(true, Ordering::SeqCst);
            proxy_pool.close().await;
            shutdown.store(true, Ordering::SeqCst);
            let _ = proxy_thread.join();
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// A routine explicit pause/quiesce arriving while `BEGIN` is briefly in
    /// flight against a healthy PostgreSQL server must let `BEGIN` finish
    /// within the bounded cleanup grace, confirm `ROLLBACK`, and return
    /// `Settled` rather than `Unsettled` (keeping the worker resumable).
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn reconcile_until_settles_healthy_begin_when_stopped_mid_setup()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::str::FromStr;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        use std::time::Duration;

        let (pg, db_name) = fresh_pg("proxiima_spg_reconcile_pause_begin").await;
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owner = owner_fixture();
            seed_uncovered_heads(pool, &owner, 1).await?;

            let (_runtime_url, platform_url) =
                proxiima_pg_testkit::split_role_urls(&db_name).await?;
            let mut parsed = sqlx::postgres::PgConnectOptions::from_str(&platform_url)?;
            let pg_host = parsed.get_host().to_owned();
            let pg_port = parsed.get_port();

            let listener = TcpListener::bind("127.0.0.1:0")?;
            let proxy_addr = listener.local_addr()?;
            listener.set_nonblocking(true)?;

            let armed = Arc::new(AtomicBool::new(false));
            let intercepted = Arc::new(AtomicBool::new(false));
            let release = Arc::new(AtomicBool::new(false));
            let shutdown = Arc::new(AtomicBool::new(false));

            let accept_armed = armed.clone();
            let accept_intercepted = intercepted.clone();
            let accept_release = release.clone();
            let accept_shutdown = shutdown.clone();
            let upstream_addr = format!("{pg_host}:{pg_port}");
            let proxy_thread = std::thread::spawn(move || {
                let mut workers = Vec::new();
                while !accept_shutdown.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((client, _)) => {
                            let Ok(upstream) = TcpStream::connect(&upstream_addr) else {
                                break;
                            };
                            let _ = client.set_nodelay(true);
                            let _ = upstream.set_nodelay(true);
                            let _ = client.set_read_timeout(Some(Duration::from_millis(50)));
                            let _ = upstream.set_read_timeout(Some(Duration::from_millis(50)));
                            let (mut c_read, mut c_write) = match client.try_clone() {
                                Ok(dup) => (client, dup),
                                Err(_) => continue,
                            };
                            let (mut u_read, mut u_write) = match upstream.try_clone() {
                                Ok(dup) => (upstream, dup),
                                Err(_) => continue,
                            };
                            let c2u_armed = accept_armed.clone();
                            let c2u_intercepted = accept_intercepted.clone();
                            let c2u_release = accept_release.clone();
                            let c2u_stop = accept_shutdown.clone();
                            workers.push(std::thread::spawn(move || {
                                let mut buf = [0_u8; 8192];
                                while !c2u_stop.load(Ordering::SeqCst) {
                                    match c_read.read(&mut buf) {
                                        Ok(0) => break,
                                        Ok(n) => {
                                            let chunk = &buf[..n];
                                            if c2u_armed.load(Ordering::SeqCst)
                                                && !c2u_intercepted.load(Ordering::SeqCst)
                                                && chunk.windows(5).any(|w| w == b"BEGIN")
                                            {
                                                c2u_intercepted.store(true, Ordering::SeqCst);
                                                while !c2u_release.load(Ordering::SeqCst)
                                                    && !c2u_stop.load(Ordering::SeqCst)
                                                {
                                                    std::thread::sleep(Duration::from_millis(10));
                                                }
                                            }
                                            if u_write.write_all(chunk).is_err() {
                                                break;
                                            }
                                        }
                                        Err(e)
                                            if e.kind() == std::io::ErrorKind::WouldBlock
                                                || e.kind() == std::io::ErrorKind::TimedOut => {}
                                        Err(_) => break,
                                    }
                                }
                            }));
                            let u2c_stop = accept_shutdown.clone();
                            workers.push(std::thread::spawn(move || {
                                let mut buf = [0_u8; 8192];
                                while !u2c_stop.load(Ordering::SeqCst) {
                                    match u_read.read(&mut buf) {
                                        Ok(0) => break,
                                        Ok(n) => {
                                            if c_write.write_all(&buf[..n]).is_err() {
                                                break;
                                            }
                                        }
                                        Err(e)
                                            if e.kind() == std::io::ErrorKind::WouldBlock
                                                || e.kind() == std::io::ErrorKind::TimedOut => {}
                                        Err(_) => break,
                                    }
                                }
                            }));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
                for worker in workers {
                    let _ = worker.join();
                }
            });

            parsed = parsed.host("127.0.0.1").port(proxy_addr.port());
            let proxy_pool = sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .acquire_timeout(Duration::from_secs(2))
                .connect_with(parsed)
                .await?;
            let proxy_platform =
                crate::PgPlatformScope::new(proxy_pool.clone(), &["proxiima_core"]).await?;

            armed.store(true, Ordering::SeqCst);
            let (stop_tx, stop) = proxiima_core::storage_ports::ReconcileStop::channel();
            let stop = stop.with_deadline(tokio::time::Instant::now() + Duration::from_secs(10));
            let pool_c = proxy_pool.clone();
            let platform_c = proxy_platform.clone();
            let task = tokio::spawn(async move {
                super::super::reconcile_embeddings_with_platform_until(
                    &pool_c,
                    &platform_c,
                    missing_only(100),
                    stale_claim_seconds(),
                    &stop,
                    &proxiima_core::storage_ports::ReconcileCursor::default(),
                )
                .await
            });
            tokio::time::timeout(Duration::from_secs(5), async {
                while !intercepted.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("proxy intercepted in-flight BEGIN");

            // Quiesce arrives while BEGIN is in flight, then healthy PG replies.
            stop_tx.stop();
            tokio::time::sleep(Duration::from_millis(40)).await;
            release.store(true, Ordering::SeqCst);

            let outcome = tokio::time::timeout(Duration::from_secs(4), task)
                .await
                .expect("routine pause during healthy BEGIN settles cleanly")??;
            assert_eq!(
                outcome,
                proxiima_core::ReconcileUntilOutcome::Stopped(
                    proxiima_core::EmbeddingReconcileOutcome::default()
                ),
                "healthy BEGIN paused by quiesce must confirm ROLLBACK and return Stopped"
            );

            proxy_pool.close().await;
            shutdown.store(true, Ordering::SeqCst);
            let _ = proxy_thread.join();
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// Even with `deadline = None`, explicit `stop` during a lock-blocked
    /// reconcile write must bound the wait to the cleanup grace and return
    /// `ReconcileUntilOutcome::Unsettled` rather than blocking indefinitely.
    #[tokio::test]
    async fn reconcile_until_bounds_locked_write_on_explicit_stop_without_deadline()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::time::Duration;

        let (pg, db_name) = fresh_pg("proxiima_spg_reconcile_stop_locked_write").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owner = owner_fixture();
            seed_uncovered_heads(pool, &owner, 1).await?;

            // Hold an advisory lock behind an embedding_jobs INSERT trigger so
            // `reconcile_page` blocks in PostgreSQL without any wall-clock deadline.
            let mut holder = pool.acquire().await?;
            sqlx::query("SELECT pg_advisory_lock(4242, 9)")
                .execute(&mut *holder)
                .await?;
            sqlx::raw_sql(
                "CREATE FUNCTION public.hold_reconcile_for_stop() RETURNS trigger
                 LANGUAGE plpgsql AS $$
                 BEGIN
                     PERFORM pg_advisory_lock(4242, 9);
                     PERFORM pg_advisory_unlock(4242, 9);
                     RETURN NULL;
                 END $$;
                 CREATE TRIGGER hold_reconcile_for_stop_trig
                 AFTER INSERT ON proxiima_core.embedding_jobs
                 FOR EACH STATEMENT
                 EXECUTE FUNCTION public.hold_reconcile_for_stop();",
            )
            .execute(pool)
            .await?;

            let (stop_tx, stop) = proxiima_core::storage_ports::ReconcileStop::channel();
            let pool_c = pool.clone();
            let platform_c = platform.clone();
            let task = tokio::spawn(async move {
                super::super::reconcile_embeddings_with_platform_until(
                    &pool_c,
                    &platform_c,
                    missing_only(100),
                    stale_claim_seconds(),
                    &stop,
                    &proxiima_core::storage_ports::ReconcileCursor::default(),
                )
                .await
            });

            // Wait until the reconcile write statement blocks on the advisory lock.
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let blocked: Option<i32> = sqlx::query_scalar(
                        "SELECT pid FROM pg_locks
                          WHERE locktype = 'advisory'
                            AND classid = 4242
                            AND objid = 9
                            AND NOT granted
                          LIMIT 1",
                    )
                    .fetch_optional(pool)
                    .await
                    .unwrap_or(None);
                    if blocked.is_some() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("reconcile write entered lock wait");

            stop_tx.stop();
            let outcome = tokio::time::timeout(Duration::from_secs(4), task)
                .await
                .expect("explicit stop without deadline must bound locked write")??;
            assert_eq!(
                outcome,
                proxiima_core::ReconcileUntilOutcome::Unsettled(
                    proxiima_core::EmbeddingReconcileOutcome::default()
                ),
                "locked write interrupted by stop without confirmed abort must report Unsettled"
            );

            sqlx::query("SELECT pg_advisory_unlock(4242, 9)")
                .execute(&mut *holder)
                .await?;
            drop(holder);
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// The bounded confirmation after a failed transaction and the worker's
    /// attempt to end a backend share one probe. On the backend's own
    /// instance it finds the backend running while it lives and gone once it
    /// exited. A probe that reaches another instance or timeline (another
    /// postmaster start, system identifier or timeline) settles nothing and
    /// terminates nothing, even where that instance shows no such pid: after
    /// a failover the old instance may still hold the transaction's locks.
    #[tokio::test]
    async fn a_backend_settles_only_on_its_own_instance() -> Result<(), Box<dyn std::error::Error>>
    {
        use proxiima_core::storage_ports::{ReconcileBackend, ReconcileBackendProbe};

        let (pg, db_name) = fresh_pg("proxiima_spg_reconcile_backend_exit").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let mut live = platform.acquire_connection().await?.detach();
            let (pid, backend_start, postmaster_start, system_identifier, timeline_id) =
                sqlx::query_as(
                    "SELECT pg_backend_pid(),
                            a.backend_start,
                            pg_postmaster_start_time(),
                            cs.system_identifier,
                            cc.timeline_id
                       FROM pg_stat_activity a
                      CROSS JOIN pg_control_system() cs
                      CROSS JOIN pg_control_checkpoint() cc
                      WHERE a.pid = pg_backend_pid()",
                )
                .fetch_one(&mut live)
                .await?;
            let backend = ReconcileBackend {
                pid,
                backend_start,
                postmaster_start,
                system_identifier,
                timeline_id,
            };
            let platform = &platform;
            let confirm = |backend| {
                super::super::reconcile::confirm_backend_exited_for_tests(platform, backend)
            };
            let end = |backend: ReconcileBackend| async move {
                super::super::end_reconcile_backend(platform, &backend).await
            };

            assert!(
                !confirm(backend).await,
                "a live backend is not confirmed gone"
            );
            for elsewhere in [
                ReconcileBackend {
                    postmaster_start: postmaster_start - time::Duration::seconds(1),
                    ..backend
                },
                ReconcileBackend {
                    system_identifier: system_identifier.wrapping_add(1),
                    ..backend
                },
                ReconcileBackend {
                    timeline_id: timeline_id.wrapping_add(1),
                    ..backend
                },
            ] {
                let absent = ReconcileBackend {
                    pid: -1,
                    ..elsewhere
                };
                assert!(!confirm(absent).await, "{absent:?}");
                assert_eq!(
                    end(absent).await?,
                    ReconcileBackendProbe::OtherInstance,
                    "{absent:?}"
                );
                assert_eq!(
                    end(elsewhere).await?,
                    ReconcileBackendProbe::OtherInstance,
                    "{elsewhere:?}"
                );
            }
            let still: i32 = sqlx::query_scalar("SELECT 1").fetch_one(&mut live).await?;
            assert_eq!(
                still, 1,
                "an attempt on another instance terminated nothing"
            );

            assert_eq!(
                end(backend).await?,
                ReconcileBackendProbe::Gone,
                "the backend's own instance ends it"
            );
            assert!(confirm(backend).await, "an ended backend is confirmed gone");
            drop(live);
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// When PostgreSQL raises an ordinary `ERROR` during `COMMIT` (here a
    /// deferred constraint trigger) and flushes `ErrorResponse` before
    /// settlement (`ReadyForQuery` / `ROLLBACK`) is confirmed, reconcile must
    /// report `ReconcileUntilOutcome::Unsettled` rather than returning an
    /// ordinary error that would allow startup to acknowledge quiescence while
    /// locks may still be held. Once PostgreSQL confirms settlement, the
    /// underlying commit error is propagated.
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn reconcile_until_reports_unsettled_when_commit_error_settlement_is_unconfirmed()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::io::{Read, Write};
        use std::net::{Shutdown, TcpListener, TcpStream};
        use std::str::FromStr;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };
        use std::time::Duration;

        let (pg, db_name) = fresh_pg("proxiima_spg_reconcile_commit_err_settle").await;
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owner = owner_fixture();
            seed_uncovered_heads(pool, &owner, 1).await?;

            // A DEFERRABLE INITIALLY DEFERRED constraint trigger fires during
            // COMMIT with an ordinary non-fatal SQLSTATE P0001 ErrorResponse.
            sqlx::raw_sql(
                "CREATE FUNCTION public.fail_reconcile_commit() RETURNS trigger
                 LANGUAGE plpgsql AS $$
                 BEGIN
                     RAISE EXCEPTION 'simulated deferred commit failure';
                 END $$;
                 CREATE CONSTRAINT TRIGGER fail_reconcile_commit_trig
                 AFTER INSERT ON proxiima_core.embedding_jobs
                 DEFERRABLE INITIALLY DEFERRED
                 FOR EACH ROW
                 EXECUTE FUNCTION public.fail_reconcile_commit();",
            )
            .execute(pool)
            .await?;

            let (_runtime_url, platform_url) =
                proxiima_pg_testkit::split_role_urls(&db_name).await?;
            let mut parsed = sqlx::postgres::PgConnectOptions::from_str(&platform_url)?;
            let pg_host = parsed.get_host().to_owned();
            let pg_port = parsed.get_port();

            let listener = TcpListener::bind("127.0.0.1:0")?;
            let proxy_addr = listener.local_addr()?;
            listener.set_nonblocking(true)?;

            let cut_after_commit_err = Arc::new(AtomicBool::new(true));
            let saw_commit_err_cut = Arc::new(AtomicBool::new(false));
            let commit_count = Arc::new(AtomicUsize::new(0));
            let shutdown = Arc::new(AtomicBool::new(false));

            let accept_cut = cut_after_commit_err.clone();
            let accept_saw = saw_commit_err_cut.clone();
            let accept_commits = commit_count.clone();
            let accept_shutdown = shutdown.clone();
            let upstream_addr = format!("{pg_host}:{pg_port}");
            let proxy_thread = std::thread::spawn(move || {
                let mut workers = Vec::new();
                while !accept_shutdown.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((client, _)) => {
                            let Ok(upstream) = TcpStream::connect(&upstream_addr) else {
                                break;
                            };
                            let _ = client.set_nodelay(true);
                            let _ = upstream.set_nodelay(true);
                            let _ = client.set_read_timeout(Some(Duration::from_millis(50)));
                            let _ = upstream.set_read_timeout(Some(Duration::from_millis(50)));
                            let watch_err = Arc::new(AtomicBool::new(false));
                            let (mut c_read, mut c_write) = match client.try_clone() {
                                Ok(dup) => (client, dup),
                                Err(_) => continue,
                            };
                            let (mut u_read, mut u_write) = match upstream.try_clone() {
                                Ok(dup) => (upstream, dup),
                                Err(_) => continue,
                            };
                            let c2u_cut = accept_cut.clone();
                            let c2u_commits = accept_commits.clone();
                            let c2u_watch = watch_err.clone();
                            let c2u_stop = accept_shutdown.clone();
                            workers.push(std::thread::spawn(move || {
                                let mut buf = [0_u8; 8192];
                                while !c2u_stop.load(Ordering::SeqCst) {
                                    match c_read.read(&mut buf) {
                                        Ok(0) => break,
                                        Ok(n) => {
                                            let chunk = &buf[..n];
                                            if c2u_cut.load(Ordering::SeqCst)
                                                && chunk.windows(7).any(|w| w == b"COMMIT\0")
                                                && c2u_commits.fetch_add(1, Ordering::SeqCst) == 1
                                            {
                                                c2u_watch.store(true, Ordering::SeqCst);
                                            }
                                            if u_write.write_all(chunk).is_err() {
                                                break;
                                            }
                                        }
                                        Err(e)
                                            if e.kind() == std::io::ErrorKind::WouldBlock
                                                || e.kind() == std::io::ErrorKind::TimedOut => {}
                                        Err(_) => break,
                                    }
                                }
                            }));
                            let u2c_watch = watch_err;
                            let u2c_saw = accept_saw.clone();
                            let u2c_stop = accept_shutdown.clone();
                            workers.push(std::thread::spawn(move || {
                                let mut buf = [0_u8; 8192];
                                let mut pending = Vec::<u8>::new();
                                while !u2c_stop.load(Ordering::SeqCst) {
                                    match u_read.read(&mut buf) {
                                        Ok(0) => break,
                                        Ok(n) => {
                                            if !u2c_watch.load(Ordering::SeqCst) {
                                                if c_write.write_all(&buf[..n]).is_err() {
                                                    break;
                                                }
                                                continue;
                                            }
                                            pending.extend_from_slice(&buf[..n]);
                                            let mut pos = 0;
                                            let mut cut = false;
                                            while pending.len().saturating_sub(pos) >= 5 {
                                                let tag = pending[pos];
                                                let len = u32::from_be_bytes([
                                                    pending[pos + 1],
                                                    pending[pos + 2],
                                                    pending[pos + 3],
                                                    pending[pos + 4],
                                                ])
                                                    as usize;
                                                let msg_len = 1 + len;
                                                if pending.len().saturating_sub(pos) < msg_len {
                                                    break;
                                                }
                                                if c_write
                                                    .write_all(&pending[pos..pos + msg_len])
                                                    .is_err()
                                                {
                                                    cut = true;
                                                    break;
                                                }
                                                pos += msg_len;
                                                if tag == b'E' {
                                                    // Deliver ErrorResponse only, then sever before
                                                    // ReadyForQuery / ROLLBACK confirmation.
                                                    let _ = c_write.flush();
                                                    u2c_saw.store(true, Ordering::SeqCst);
                                                    let _ = c_write.shutdown(Shutdown::Both);
                                                    let _ = u_read.shutdown(Shutdown::Both);
                                                    cut = true;
                                                    break;
                                                }
                                            }
                                            if cut {
                                                break;
                                            }
                                            pending.drain(..pos);
                                        }
                                        Err(e)
                                            if e.kind() == std::io::ErrorKind::WouldBlock
                                                || e.kind() == std::io::ErrorKind::TimedOut => {}
                                        Err(_) => break,
                                    }
                                }
                            }));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
                for worker in workers {
                    let _ = worker.join();
                }
            });

            parsed = parsed.host("127.0.0.1").port(proxy_addr.port());
            let proxy_pool = sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .acquire_timeout(Duration::from_secs(2))
                .connect_with(parsed)
                .await?;
            let proxy_platform =
                crate::PgPlatformScope::new(proxy_pool.clone(), &["proxiima_core"]).await?;

            // 1. ErrorResponse delivered without ReadyForQuery / ROLLBACK confirmation -> Unsettled.
            let (_tx, stop) = proxiima_core::storage_ports::ReconcileStop::channel();
            let stop = stop.with_deadline(tokio::time::Instant::now() + Duration::from_secs(5));
            let outcome = super::super::reconcile_embeddings_with_platform_until(
                &proxy_pool,
                &proxy_platform,
                missing_only(100),
                stale_claim_seconds(),
                &stop,
                &proxiima_core::storage_ports::ReconcileCursor::default(),
            )
            .await?;
            assert!(
                saw_commit_err_cut.load(Ordering::SeqCst),
                "proxy must have delivered COMMIT ErrorResponse and cut before settlement"
            );
            assert_eq!(
                outcome,
                proxiima_core::ReconcileUntilOutcome::Unsettled(
                    proxiima_core::EmbeddingReconcileOutcome::default()
                ),
                "COMMIT ErrorResponse without confirmed settlement must report Unsettled"
            );

            // 2. When PostgreSQL confirms settlement, the underlying commit error propagates.
            cut_after_commit_err.store(false, Ordering::SeqCst);
            let (_tx2, stop2) = proxiima_core::storage_ports::ReconcileStop::channel();
            let stop2 = stop2.with_deadline(tokio::time::Instant::now() + Duration::from_secs(5));
            let err = super::super::reconcile_embeddings_with_platform_until(
                &proxy_pool,
                &proxy_platform,
                missing_only(100),
                stale_claim_seconds(),
                &stop2,
                &proxiima_core::storage_ports::ReconcileCursor::default(),
            )
            .await
            .expect_err("confirmed COMMIT error must propagate");
            assert!(
                err.to_string().contains("SQLSTATE P0001"),
                "unexpected error: {err}"
            );

            proxy_pool.close().await;
            shutdown.store(true, Ordering::SeqCst);
            let _ = proxy_thread.join();
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// If the TCP connection drops after `BEGIN` reaches PostgreSQL but before
    /// `CommandComplete` reaches `SQLx`, reconcile cannot prove whether
    /// PostgreSQL finished aborting the session and must report
    /// `ReconcileUntilOutcome::Unsettled` rather than returning an ordinary
    /// storage error that would let startup proceed to quiescence.
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn reconcile_until_reports_unsettled_on_disconnect_after_begin()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::io::{Read, Write};
        use std::net::{Shutdown, TcpListener, TcpStream};
        use std::str::FromStr;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        use std::time::Duration;

        let (pg, db_name) = fresh_pg("proxiima_spg_reconcile_begin_disconnect").await;
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owner = owner_fixture();
            seed_uncovered_heads(pool, &owner, 1).await?;

            let (_runtime_url, platform_url) =
                proxiima_pg_testkit::split_role_urls(&db_name).await?;
            let mut parsed = sqlx::postgres::PgConnectOptions::from_str(&platform_url)?;
            let pg_host = parsed.get_host().to_owned();
            let pg_port = parsed.get_port();

            let listener = TcpListener::bind("127.0.0.1:0")?;
            let proxy_addr = listener.local_addr()?;
            listener.set_nonblocking(true)?;

            let armed = Arc::new(AtomicBool::new(false));
            let cut_done = Arc::new(AtomicBool::new(false));
            let shutdown = Arc::new(AtomicBool::new(false));

            let accept_armed = armed.clone();
            let accept_cut = cut_done.clone();
            let accept_shutdown = shutdown.clone();
            let upstream_addr = format!("{pg_host}:{pg_port}");
            let proxy_thread = std::thread::spawn(move || {
                let mut workers = Vec::new();
                while !accept_shutdown.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((client, _)) => {
                            let Ok(upstream) = TcpStream::connect(&upstream_addr) else {
                                break;
                            };
                            let _ = client.set_nodelay(true);
                            let _ = upstream.set_nodelay(true);
                            let _ = client.set_read_timeout(Some(Duration::from_millis(50)));
                            let _ = upstream.set_read_timeout(Some(Duration::from_millis(50)));
                            let drop_reply = Arc::new(AtomicBool::new(false));
                            let (mut c_read, mut c_write) = match client.try_clone() {
                                Ok(dup) => (client, dup),
                                Err(_) => continue,
                            };
                            let (mut u_read, mut u_write) = match upstream.try_clone() {
                                Ok(dup) => (upstream, dup),
                                Err(_) => continue,
                            };
                            let c2u_armed = accept_armed.clone();
                            let c2u_drop = drop_reply.clone();
                            let c2u_stop = accept_shutdown.clone();
                            workers.push(std::thread::spawn(move || {
                                let mut buf = [0_u8; 8192];
                                while !c2u_stop.load(Ordering::SeqCst) {
                                    match c_read.read(&mut buf) {
                                        Ok(0) => break,
                                        Ok(n) => {
                                            let chunk = &buf[..n];
                                            if c2u_armed.load(Ordering::SeqCst)
                                                && chunk.windows(5).any(|w| w == b"BEGIN")
                                            {
                                                c2u_drop.store(true, Ordering::SeqCst);
                                            }
                                            if u_write.write_all(chunk).is_err() {
                                                break;
                                            }
                                        }
                                        Err(e)
                                            if e.kind() == std::io::ErrorKind::WouldBlock
                                                || e.kind() == std::io::ErrorKind::TimedOut => {}
                                        Err(_) => break,
                                    }
                                }
                            }));
                            let u2c_drop = drop_reply;
                            let u2c_cut = accept_cut.clone();
                            let u2c_stop = accept_shutdown.clone();
                            workers.push(std::thread::spawn(move || {
                                let mut buf = [0_u8; 8192];
                                while !u2c_stop.load(Ordering::SeqCst) {
                                    match u_read.read(&mut buf) {
                                        Ok(0) => break,
                                        Ok(n) => {
                                            if u2c_drop.load(Ordering::SeqCst) {
                                                // PostgreSQL replied to BEGIN; sever client before
                                                // CommandComplete reaches SQLx.
                                                u2c_cut.store(true, Ordering::SeqCst);
                                                let _ = c_write.shutdown(Shutdown::Both);
                                                let _ = u_read.shutdown(Shutdown::Both);
                                                break;
                                            }
                                            if c_write.write_all(&buf[..n]).is_err() {
                                                break;
                                            }
                                        }
                                        Err(e)
                                            if e.kind() == std::io::ErrorKind::WouldBlock
                                                || e.kind() == std::io::ErrorKind::TimedOut => {}
                                        Err(_) => break,
                                    }
                                }
                            }));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
                for worker in workers {
                    let _ = worker.join();
                }
            });

            parsed = parsed.host("127.0.0.1").port(proxy_addr.port());
            let proxy_pool = sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .acquire_timeout(Duration::from_secs(2))
                .connect_with(parsed)
                .await?;
            let proxy_platform =
                crate::PgPlatformScope::new(proxy_pool.clone(), &["proxiima_core"]).await?;

            armed.store(true, Ordering::SeqCst);
            let (_tx, stop) = proxiima_core::storage_ports::ReconcileStop::channel();
            let stop = stop.with_deadline(tokio::time::Instant::now() + Duration::from_secs(5));
            let outcome = super::super::reconcile_embeddings_with_platform_until(
                &proxy_pool,
                &proxy_platform,
                missing_only(100),
                stale_claim_seconds(),
                &stop,
                &proxiima_core::storage_ports::ReconcileCursor::default(),
            )
            .await?;
            assert!(
                cut_done.load(Ordering::SeqCst),
                "proxy must have forwarded BEGIN and dropped its CommandComplete reply"
            );
            assert_eq!(
                outcome,
                proxiima_core::ReconcileUntilOutcome::Unsettled(
                    proxiima_core::EmbeddingReconcileOutcome::default()
                ),
                "disconnect after BEGIN must report Unsettled rather than an ordinary error"
            );

            proxy_pool.close().await;
            shutdown.store(true, Ordering::SeqCst);
            let _ = proxy_thread.join();
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// When another session holds an uncommitted `INSERT` for the `embedding`
    /// maintenance lease row (so `FOR UPDATE NOWAIT` sees no committed row),
    /// competing `try_acquire` must hit its bounded `lock_timeout`, map lock
    /// contention to `Ok(None)` without waiting for the first session to commit
    /// or roll back, and succeed once that transaction releases.
    #[tokio::test]
    async fn maintenance_lease_returns_busy_on_uncommitted_insert_contention()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::time::Duration;

        let (pg, db_name) = fresh_pg("proxiima_spg_lease_uncommitted_insert").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let mut holder_tx = platform.begin().await?;
            sqlx::query(
                "INSERT INTO proxiima_core.maintenance_lease (name, holder, expires_at)
                      VALUES ('embedding', $1, clock_timestamp() + interval '60 seconds')",
            )
            .bind(Uuid::now_v7())
            .execute(holder_tx.as_mut())
            .await?;

            // Keep the insert uncommitted until the contender returns. The
            // timeout is a hang guard for a contender waiting on this transaction.
            let contender = tokio::time::timeout(
                Duration::from_secs(1),
                crate::maintenance_lease::MaintenanceLease::try_acquire_with_timing_for_tests(
                    &platform,
                    crate::maintenance_lease::LeaseName::Embedding,
                    Duration::from_secs(30),
                    Duration::from_secs(60),
                ),
            )
            .await
            .expect("competing acquire must not wait behind uncommitted INSERT")?;
            assert!(
                contender.is_none(),
                "contending acquire against uncommitted INSERT must return busy (Ok(None))"
            );

            // Once the uncommitted INSERT rolls back, acquisition succeeds cleanly.
            holder_tx.rollback().await?;
            let acquired =
                crate::maintenance_lease::MaintenanceLease::try_acquire_with_timing_for_tests(
                    &platform,
                    crate::maintenance_lease::LeaseName::Embedding,
                    Duration::from_secs(30),
                    Duration::from_secs(60),
                )
                .await?
                .expect("acquire succeeds after uncommitted INSERT rolls back");
            acquired.release().await?;
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// A blocked owner-page query stopped by its PostgreSQL transaction timer
    /// reports `Stopped` once the backend exit is confirmed.
    #[tokio::test]
    async fn owner_page_until_reports_stopped_when_pg_timeout_is_confirmed()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::time::Duration;

        let (pg, db_name) = fresh_pg("proxiima_spg_owner_page_pg_timeout_stopped").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owner = owner_fixture();
            seed_uncovered_heads(pool, &owner, 1).await?;

            // Hold the lock through settlement, so PostgreSQL's transaction
            // timer drives the outcome independently of the caller clock.
            let mut lock_tx = pool.begin().await?;
            sqlx::raw_sql("LOCK TABLE proxiima_core.owners IN ACCESS EXCLUSIVE MODE")
                .execute(lock_tx.as_mut())
                .await?;

            let outcome = tokio::time::timeout(
                Duration::from_secs(5),
                super::super::reconcile::owner_page_with_pg_timeout_for_tests(&platform),
            )
            .await
            .expect("PostgreSQL must stop the blocked owner-page read")?;
            assert_eq!(
                outcome,
                proxiima_core::OwnerPageUntilOutcome::Stopped,
                "confirmed PG deadline timeout must report Stopped, not normal exhaustion"
            );
            lock_tx.rollback().await?;
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// An `ACCESS EXCLUSIVE` table lock on `proxiima_core.maintenance_lease`
    /// must cause `try_acquire` to fail fast via its transaction-local
    /// `lock_timeout` cap and return `Ok(None)` without blocking, and the cap
    /// must preserve any tighter positive session `lock_timeout`.
    #[tokio::test]
    async fn maintenance_lease_returns_busy_on_table_lock_and_preserves_tighter_lock_timeout()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::time::Duration;

        let (pg, db_name) = fresh_pg("proxiima_spg_lease_table_lock_timeout").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let mut lock_tx = pool.begin().await?;
            sqlx::raw_sql("LOCK TABLE proxiima_core.maintenance_lease IN ACCESS EXCLUSIVE MODE")
                .execute(lock_tx.as_mut())
                .await?;

            // `lock_tx` stays open until the contender returns, so Busy proves
            // the `lock_timeout` cap ended the wait. The timeout is only a hang guard.
            let contender = tokio::time::timeout(
                Duration::from_secs(1),
                crate::maintenance_lease::MaintenanceLease::try_acquire_with_timing_for_tests(
                    &platform,
                    crate::maintenance_lease::LeaseName::Embedding,
                    Duration::from_secs(30),
                    Duration::from_secs(60),
                ),
            )
            .await
            .expect("competing acquire must not hang behind ACCESS EXCLUSIVE table lock")?;
            assert!(
                contender.is_none(),
                "table-locked acquire must return busy (Ok(None))"
            );

            lock_tx.rollback().await?;

            // Verify the SQL cap preserves a tighter positive session `lock_timeout`.
            let mut conn = pool.acquire().await?;
            sqlx::query("SET lock_timeout = '10ms'")
                .execute(conn.as_mut())
                .await?;
            let mut check_tx = sqlx::Acquire::begin(&mut *conn).await?;
            let applied: String = sqlx::query_scalar(
                "SELECT set_config(
                            'lock_timeout',
                            (CASE
                                WHEN s.setting::bigint <= 0 OR s.setting::bigint > 50 THEN '50'
                                ELSE s.setting
                             END) || 'ms',
                            true
                        )
                   FROM pg_catalog.pg_settings s
                  WHERE s.name = 'lock_timeout'",
            )
            .fetch_one(check_tx.as_mut())
            .await?;
            assert_eq!(applied, "10ms", "tighter session lock_timeout must be kept");
            check_tx.rollback().await?;
            sqlx::query("RESET lock_timeout")
                .execute(conn.as_mut())
                .await?;
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// After acquiring the embedding maintenance lease, if another session
    /// locks the lease row, fenced orphan sweeps and reconciliation must fail
    /// fast with `StorageError::Unavailable` inside `assert_held_in_tx` rather
    /// than stalling; and expired-lease takeover under a table `SHARE` lock
    /// (where `FOR UPDATE NOWAIT` succeeds and `UPDATE` hits `55P03`) must
    /// classify contention as busy (`Ok(None)`), not an error.
    #[tokio::test]
    async fn maintenance_lease_fenced_write_bounds_row_lock_contention_and_share_lock_takeover()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::time::Duration;

        let (pg, db_name) = fresh_pg("proxiima_spg_lease_fence_lock_and_share").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owner = owner_fixture();
            seed_uncovered_heads(pool, &owner, 1).await?;

            let lock = pg
                .try_embedding_maintenance_lock()
                .await?
                .expect("holder acquired lease");

            // Lock the lease row in a second session while the holder tries to
            // run fenced writes.
            let mut row_lock_tx = platform.begin().await?;
            sqlx::query(
                "SELECT 1 FROM proxiima_core.maintenance_lease WHERE name = 'embedding' FOR UPDATE",
            )
            .fetch_one(row_lock_tx.as_mut())
            .await?;

            let sweep_err = tokio::time::timeout(
                Duration::from_secs(2),
                pg.sweep_orphan_embedding_rows_with_lock(&lock),
            )
            .await
            .expect("fenced orphan sweep must not stall on locked lease row")
            .expect_err("locked lease row must fail fenced orphan sweep");
            assert!(
                matches!(sweep_err, StorageError::Unavailable(_)),
                "expected Unavailable, got {sweep_err:?}"
            );

            let rec_err = tokio::time::timeout(
                Duration::from_secs(2),
                pg.reconcile_embeddings_with_lock(missing_only(100), &lock),
            )
            .await
            .expect("fenced reconcile must not stall on locked lease row")
            .expect_err("locked lease row must fail fenced reconcile");
            assert!(
                matches!(rec_err, StorageError::Unavailable(_)),
                "expected Unavailable, got {rec_err:?}"
            );

            row_lock_tx.rollback().await?;

            // Expire the lease row, then hold a table SHARE lock: `SELECT ...
            // FOR UPDATE NOWAIT` acquires ROW SHARE (compatible with SHARE),
            // while the takeover `UPDATE` requires ROW EXCLUSIVE and hits
            // `55P03`, which must be classified as busy (`Ok(None)`).
            sqlx::query(
                "UPDATE proxiima_core.maintenance_lease
                    SET expires_at = clock_timestamp() - interval '1 second'
                  WHERE name = 'embedding'",
            )
            .execute(pool)
            .await?;
            let mut share_tx = pool.begin().await?;
            sqlx::raw_sql("LOCK TABLE proxiima_core.maintenance_lease IN SHARE MODE")
                .execute(share_tx.as_mut())
                .await?;

            let takeover = tokio::time::timeout(
                Duration::from_secs(2),
                crate::maintenance_lease::MaintenanceLease::try_acquire_with_timing_for_tests(
                    &platform,
                    crate::maintenance_lease::LeaseName::Embedding,
                    Duration::from_secs(30),
                    Duration::from_secs(60),
                ),
            )
            .await
            .expect("takeover under SHARE lock must not hang")?;
            assert!(
                takeover.is_none(),
                "takeover UPDATE hitting 55P03 under SHARE lock must return busy (Ok(None))"
            );

            share_tx.rollback().await?;
            drop(lock);
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// When a live memory is transferred from `owner_a` to `owner_b` while
    /// single-owner reconciliation for `owner_a` is blocked on `FOR UPDATE OF m`,
    /// PostgreSQL READ COMMITTED re-evaluates `m.owner_id = e.owner_id` after
    /// the transfer commits and reconciliation skips the row instead of
    /// enqueuing a job under `owner_a`.
    #[tokio::test]
    async fn reconcile_skips_memory_transferred_to_another_owner_while_waiting_on_row_lock()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::time::Duration;

        let (pg, db_name) = fresh_pg("proxiima_spg_reconcile_transfer_race").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owner_a = owner_fixture();
            let owner_b = OwnerId::new(Uuid::now_v7());
            crate::test_fixtures::create_user(pool, owner_b.as_user()).await?;
            seed_uncovered_heads(pool, &owner_a, 1).await?;
            let memory_id: Uuid = sqlx::query_scalar(
                "SELECT t FROM proxiima_core.memory WHERE owner_id = $1 LIMIT 1",
            )
            .bind(owner_a.into_inner())
            .fetch_one(pool)
            .await?;

            // Start an uncommitted ownership transfer holding the row lock on
            // `proxiima_core.memory` (so reconcile for `owner_a` sees `owner_a`
            // in its snapshot, then blocks on `FOR UPDATE OF m`).
            let mut transfer_tx = pool.begin().await?;
            sqlx::query(
                "UPDATE proxiima_core.memory
                    SET owner_id = $2
                  WHERE t = $1",
            )
            .bind(memory_id)
            .bind(owner_b.into_inner())
            .execute(transfer_tx.as_mut())
            .await?;

            let pool_c = pool.clone();
            let platform_c = platform.clone();
            let owners_filter = vec![owner_a];
            let rec_task = tokio::spawn(async move {
                let mut opts = missing_only(100);
                opts.owners = Some(&owners_filter);
                super::super::reconcile_embeddings_with_platform(
                    &pool_c,
                    &platform_c,
                    opts,
                    stale_claim_seconds(),
                )
                .await
            });

            // Wait until reconcile blocks on the memory row lock.
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let waiting: i64 = sqlx::query_scalar(
                        "SELECT count(*)::bigint
                           FROM pg_stat_activity
                          WHERE datname = current_database()
                            AND wait_event_type = 'Lock'
                            AND query LIKE '%WITH RECURSIVE named AS%'",
                    )
                    .fetch_one(pool)
                    .await
                    .unwrap_or(0);
                    if waiting > 0 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("reconcile entered row-lock wait on memory");

            // Commit the transfer so `m.owner_id` becomes `owner_b`.
            transfer_tx.commit().await?;

            let outcome = tokio::time::timeout(Duration::from_secs(5), rec_task)
                .await
                .expect("reconcile finishes after transfer commits")??;
            assert_eq!(
                outcome.enqueued, 0,
                "transferred memory must not be enqueued for owner_a"
            );
            assert_eq!(
                outcome.scanned, 0,
                "transferred memory must fail the lock-time owner join"
            );

            let jobs_for_a: i64 = sqlx::query_scalar(
                "SELECT count(*)::bigint
                   FROM proxiima_core.embedding_jobs
                  WHERE owner_id = $1
                    AND entity_id = $2",
            )
            .bind(owner_a.into_inner())
            .bind(memory_id)
            .fetch_one(pool)
            .await?;
            assert_eq!(
                jobs_for_a, 0,
                "no embedding job may be queued under old owner_a"
            );
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// Wait until a backend of this database waits on an advisory lock.
    async fn wait_for_an_advisory_waiter(
        pool: &sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        wait_for_advisory_waiters(pool, 1).await
    }

    /// Wait until at least `count` backends wait on an advisory lock.
    async fn wait_for_advisory_waiters(
        pool: &sqlx::PgPool,
        count: i64,
    ) -> Result<(), Box<dyn std::error::Error>> {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let waiting: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_locks
                      WHERE locktype = 'advisory' AND NOT granted
                        AND database = (SELECT oid FROM pg_database
                                         WHERE datname = current_database())",
                )
                .fetch_one(pool)
                .await?;
                if waiting >= count {
                    return Ok::<(), sqlx::Error>(());
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| "too few backends waited on an advisory lock")??;
        Ok(())
    }

    async fn stored_floor(
        pool: &sqlx::PgPool,
        owner: &OwnerId,
    ) -> Result<Option<i64>, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT min_revision FROM proxiima_core.embedding_route_revisions WHERE owner_id = $1",
        )
        .bind(owner.into_inner())
        .fetch_optional(pool)
        .await
    }

    /// An Owner with one embedded Fact and one queued job, its floor at 1.
    async fn owner_with_embedding_state(
        pg: &crate::PgStorage,
        platform: &crate::PgPlatformScope,
    ) -> Result<OwnerId, Box<dyn std::error::Error>> {
        let owner = owner_fixture();
        let permit = owner_fact_write_permit(&owner).await?;
        pg.ingest_fact_atomic(&permit, &fact_draft("embedded"), Some("stub-fact-embed"))
            .await?;
        let claims = claim_pending_embedding_jobs(pg.pool_for_tests(), 1, &[], &[]).await?;
        insert_claimed_fact_embedding(pg, &claims[0], [0.1, 0.2, 0.3]).await?;
        pg.ingest_fact_atomic(&permit, &fact_draft("queued"), Some("stub-fact-embed"))
            .await?;
        super::super::advance_embedding_route_revision(
            pg.pool_for_tests(),
            platform,
            &owner,
            1,
            &[],
        )
        .await?;
        Ok(owner)
    }

    /// The embedding-state legs of a whole-owner erase, run in `erase`,
    /// which holds the Owner's fence exclusively: the vectors, heads and
    /// jobs go, the floor row stays (`EraseRule::Never`).
    async fn erase_embedding_state(
        erase: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        owner: &OwnerId,
    ) -> Result<(), sqlx::Error> {
        for delete in [
            "DELETE FROM proxiima_core.embeddings WHERE owner_id = $1",
            "DELETE FROM proxiima_core.embedding_heads WHERE owner_id = $1",
            "DELETE FROM proxiima_core.embedding_jobs WHERE owner_id = $1",
        ] {
            sqlx::query(delete)
                .bind(owner.into_inner())
                .execute(&mut **erase)
                .await?;
        }
        Ok(())
    }

    /// Rows `owner` still has in the embedding vectors, heads and jobs.
    async fn embedding_state_rows(
        pool: &sqlx::PgPool,
        owner: &OwnerId,
    ) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM proxiima_core.embeddings WHERE owner_id = $1)
                  + (SELECT count(*) FROM proxiima_core.embedding_heads WHERE owner_id = $1)
                  + (SELECT count(*) FROM proxiima_core.embedding_jobs WHERE owner_id = $1)",
        )
        .bind(owner.into_inner())
        .fetch_one(pool)
        .await
    }

    async fn jobs_of(pool: &sqlx::PgPool, entity_id: Uuid) -> Result<Vec<String>, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT status::text FROM proxiima_core.embedding_jobs WHERE entity_id = $1",
        )
        .bind(entity_id)
        .fetch_all(pool)
        .await
    }

    /// A whole-owner erase holds the Owner's fence exclusively and deletes
    /// its vectors, heads and jobs while a purge of the Owner at revision 2
    /// starts: the purge waits on the fence before it reads or raises the
    /// floor, the erase's deletes go through, both commit with no deadlock,
    /// and the floor the erase kept rises to 2.
    #[tokio::test]
    async fn a_purge_waits_on_the_owner_fence_behind_an_erase()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_purge_erase").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests().clone();
            let owner = owner_with_embedding_state(&pg, &platform).await?;
            assert!(embedding_state_rows(&pool, &owner).await? > 0);

            let mut erase = platform.begin().await?;
            sqlx::query("SELECT proxiima_core.lock_owner_fences($1, true)")
                .bind(vec![owner.into_inner()])
                .execute(&mut *erase)
                .await?;
            let (purge_pool, purge_platform) = (pool.clone(), platform.clone());
            let purge = tokio::spawn(async move {
                super::super::purge_embedding_spaces(
                    &purge_pool,
                    &purge_platform,
                    &owner,
                    std::slice::from_ref(&*STUB_SPACE),
                    100,
                    Some(2),
                )
                .await
            });
            wait_for_an_advisory_waiter(&pool).await?;
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                erase_embedding_state(&mut erase, &owner),
            )
            .await
            .map_err(|_| "the erase's deletes waited on the purge")??;
            erase.commit().await?;
            let purged = tokio::time::timeout(std::time::Duration::from_secs(10), purge)
                .await
                .map_err(|_| "the purge never finished after the erase")??;
            assert!(
                purged.is_ok(),
                "the purge commits after the erase: {purged:?}"
            );
            assert_eq!(embedding_state_rows(&pool, &owner).await?, 0);
            assert_eq!(stored_floor(&pool, &owner).await?, Some(2));
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// A whole-owner erase holds the Owner's fence exclusively and deletes
    /// its vectors, heads and jobs while a write fence raising the floor to 2
    /// and a purge at revision 3 start: the raise waits on the owner fence,
    /// the purge waits behind it on the route revision lock, the erase's
    /// deletes go through, and all three commit in that order with no
    /// deadlock. The floor the erase kept only rises: a purge at revision 1
    /// afterwards is refused and deletes nothing.
    #[tokio::test]
    async fn a_fence_and_a_purge_wait_on_the_owner_fence_behind_an_erase()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_fence_erase").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests().clone();
            let owner = owner_with_embedding_state(&pg, &platform).await?;

            let mut erase = platform.begin().await?;
            sqlx::query("SELECT proxiima_core.lock_owner_fences($1, true)")
                .bind(vec![owner.into_inner()])
                .execute(&mut *erase)
                .await?;
            let (fence_pool, fence_platform) = (pool.clone(), platform.clone());
            let fence = tokio::spawn(async move {
                super::super::advance_embedding_route_revision(
                    &fence_pool,
                    &fence_platform,
                    &owner,
                    2,
                    &[],
                )
                .await
            });
            wait_for_an_advisory_waiter(&pool).await?;
            let (purge_pool, purge_platform) = (pool.clone(), platform.clone());
            let purge = tokio::spawn(async move {
                super::super::purge_embedding_spaces(
                    &purge_pool,
                    &purge_platform,
                    &owner,
                    std::slice::from_ref(&*STUB_SPACE),
                    100,
                    Some(3),
                )
                .await
            });
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    let waiting: i64 = sqlx::query_scalar(
                        "SELECT count(*)::bigint FROM pg_locks
                          WHERE locktype = 'advisory' AND NOT granted
                            AND database = (SELECT oid FROM pg_database
                                             WHERE datname = current_database())",
                    )
                    .fetch_one(&pool)
                    .await?;
                    if waiting >= 2 {
                        return Ok::<(), sqlx::Error>(());
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .map_err(|_| "the purge never waited behind the raise")??;
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                erase_embedding_state(&mut erase, &owner),
            )
            .await
            .map_err(|_| "the erase's deletes waited on the raise")??;
            erase.commit().await?;
            let raised = tokio::time::timeout(std::time::Duration::from_secs(10), fence)
                .await
                .map_err(|_| "the raise never finished after the erase")??;
            assert_eq!(raised?, 2, "the raise runs after the erase");
            let purged = tokio::time::timeout(std::time::Duration::from_secs(10), purge)
                .await
                .map_err(|_| "the purge never finished after the raise")??;
            assert!(purged.is_ok(), "the purge commits last: {purged:?}");
            assert_eq!(embedding_state_rows(&pool, &owner).await?, 0);
            assert_eq!(stored_floor(&pool, &owner).await?, Some(3));

            let lagging =
                super::super::purge_embedding_spaces(&pool, &platform, &owner, &[], 100, Some(1))
                    .await;
            assert!(
                matches!(lagging, Err(StorageError::RouteRevisionStale(_))),
                "the floor the erase kept refuses a lower revision: {lagging:?}"
            );
            assert_eq!(stored_floor(&pool, &owner).await?, Some(3));
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// A job claimed under route revision 1 whose Owner's minimum a purge
    /// raised to 2 before the provider's refusal settled: the permanent
    /// failure at revision 1 is refused under the route revision lock and
    /// leaves the job `processing`; at revision 2 it fails the job.
    #[tokio::test]
    async fn a_permanent_failure_below_the_minimum_fails_nothing()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_permanent_floor").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owner = owner_fixture();
            let permit = owner_fact_write_permit(&owner).await?;
            let written = pg
                .ingest_fact_atomic(&permit, &fact_draft("refused"), Some("stub-fact-embed"))
                .await?;
            let entity_id = written.memory_id.into_inner();
            let claims = claim_pending_embedding_jobs(pool, 1, &[], &[]).await?;
            super::super::advance_embedding_route_revision(pool, &platform, &owner, 2, &[]).await?;

            let stale = fail_embedding_job_permanently(
                pool,
                &platform,
                &claims[0],
                Some(1),
                "refused under the retired route",
            )
            .await;
            assert!(
                matches!(stale, Err(StorageError::RouteRevisionStale(_))),
                "a refusal routed below the minimum fails nothing: {stale:?}"
            );
            assert_eq!(job_state(pool, entity_id).await?.0, "processing");

            fail_embedding_job_permanently(
                pool,
                &platform,
                &claims[0],
                Some(2),
                "refused under the current route",
            )
            .await?;
            assert_eq!(job_state(pool, entity_id).await?.0, "failed_permanent");
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// A destination routed to no embeddings at revision 1, transferred to
    /// after another replica enabled `stub-fact-embed` for it at revision 2
    /// and raised its minimum to 2: the transfer fails closed and the
    /// source's vector in that space stays.
    #[tokio::test]
    async fn a_transfer_routed_to_no_space_below_the_minimum_keeps_the_vectors()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_transfer_floor").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let source = owner_fixture();
            let permit = owner_fact_write_permit(&source).await?;
            let written = pg
                .ingest_fact_atomic(
                    &permit,
                    &fact_draft("embedded before the transfer"),
                    Some("stub-fact-embed"),
                )
                .await?;
            let claims = claim_pending_embedding_jobs(pool, 1, &[], &[]).await?;
            insert_claimed_fact_embedding(&pg, &claims[0], [0.1, 0.2, 0.3]).await?;
            assert_eq!(count_fact_embeddings(pool, written.memory_id).await?, 1);

            let destination = OwnerId::from(GroupId::new(Uuid::now_v7()));
            let routed_to_none = proxiima_core::embedding::EmbeddingRoute::none()
                .with_revision(1)
                .write_spaces(destination);
            super::super::advance_embedding_route_revision(pool, &platform, &destination, 2, &[])
                .await?;
            let registry = SpiiceRegistry::new().freeze_or_panic_for_tests();
            let surfaces = proxiima_core::owner_inverse::OwnerSurfaces::for_registry(&registry);
            let refused = pg
                .transfer_to_owner(
                    &OwnerWritePermit::transfer_for_tests(source, MemoryKind::Fact, destination),
                    EntityId::Memory(written.memory_id),
                    destination,
                    &surfaces,
                    &routed_to_none,
                )
                .await;
            assert!(
                matches!(refused, Err(StorageError::RouteRevisionStale(_))),
                "a route read below the destination's minimum moves nothing: {refused:?}"
            );
            assert_eq!(
                count_fact_embeddings(pool, written.memory_id).await?,
                1,
                "the source's vector stays"
            );
            let owner: Uuid =
                sqlx::query_scalar("SELECT owner_id FROM proxiima_core.memory WHERE t = $1")
                    .bind(written.memory_id.into_inner())
                    .fetch_one(pool)
                    .await?;
            assert_eq!(owner, source.into_inner());
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// A source fact with a vector in `stub-fact-embed`, and a destination
    /// whose minimum route revision is `floor`.
    async fn a_transfer_into_a_floor(
        pg: &crate::PgStorage,
        platform: &crate::PgPlatformScope,
        floor: u64,
    ) -> Result<(OwnerId, OwnerId, MemoryId), Box<dyn std::error::Error>> {
        let pool = pg.pool_for_tests();
        let source = owner_fixture();
        let permit = owner_fact_write_permit(&source).await?;
        let written = pg
            .ingest_fact_atomic(
                &permit,
                &fact_draft("embedded before the transfer"),
                Some("stub-fact-embed"),
            )
            .await?;
        let claims = claim_pending_embedding_jobs(pool, 1, &[], &[]).await?;
        insert_claimed_fact_embedding(pg, &claims[0], [0.1, 0.2, 0.3]).await?;
        let destination = OwnerId::from(GroupId::new(Uuid::now_v7()));
        super::super::advance_embedding_route_revision(pool, platform, &destination, floor, &[])
            .await?;
        Ok((source, destination, written.memory_id))
    }

    /// A write of `owner` at `revision` in `stub-fact-embed`, admitted in an
    /// open transaction.
    async fn an_open_write_at(
        platform: &crate::PgPlatformScope,
        owner: OwnerId,
        revision: u64,
    ) -> Result<sqlx::Transaction<'static, sqlx::Postgres>, StorageError> {
        let mut tx = platform.begin().await?;
        super::super::admit_write_routes_tx(
            tx.as_mut(),
            &[(owner, Some(revision), std::slice::from_ref(&*STUB_SPACE))],
        )
        .await?
        .persist(tx.as_mut())
        .await?;
        Ok(tx)
    }

    /// A transfer into a destination whose route at its minimum, revision 7,
    /// names no space, admitted and then waiting on the source's owner fence,
    /// while a write enables `stub-fact-embed` for the destination at
    /// revision 8: the write's raise waits until the transfer commits, so the
    /// transfer never drops the incoming vector after revision 8 committed.
    #[tokio::test]
    async fn a_raise_above_an_admitted_transfer_waits_for_it()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_transfer_raise_after").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests().clone();
            let (source, destination, memory) = a_transfer_into_a_floor(&pg, &platform, 7).await?;
            let mut fence = platform.begin().await?;
            sqlx::query("SELECT proxiima_core.lock_owner_fences($1, true)")
                .bind(vec![source.into_inner()])
                .execute(&mut *fence)
                .await?;

            let routed_to_none = proxiima_core::embedding::EmbeddingRoute::none()
                .with_revision(7)
                .write_spaces(destination);
            let registry = SpiiceRegistry::new().freeze_or_panic_for_tests();
            let surfaces = proxiima_core::owner_inverse::OwnerSurfaces::for_registry(&registry);
            let permit =
                OwnerWritePermit::transfer_for_tests(source, MemoryKind::Fact, destination);
            let transfer = pg.transfer_to_owner(
                &permit,
                EntityId::Memory(memory),
                destination,
                &surfaces,
                &routed_to_none,
            );
            tokio::pin!(transfer);
            tokio::select! {
                done = &mut transfer => {
                    return Err(format!("the transfer passed the held fence: {done:?}").into());
                }
                waited = wait_for_an_advisory_waiter(&pool) => waited?,
            }
            let raise_platform = platform.clone();
            let mut raise = tokio::spawn(async move {
                an_open_write_at(&raise_platform, destination, 8)
                    .await?
                    .commit()
                    .await
                    .map_err(crate::error::map_err)
            });
            tokio::select! {
                done = &mut transfer => {
                    return Err(format!("the transfer passed the held fence: {done:?}").into());
                }
                raised = &mut raise => {
                    return Err(format!(
                        "revision 8 committed while a revision-7 transfer was admitted: {raised:?}"
                    )
                    .into());
                }
                waited = wait_for_advisory_waiters(&pool, 2) => waited?,
            }

            fence.commit().await?;
            let moved = tokio::time::timeout(std::time::Duration::from_secs(10), &mut transfer)
                .await
                .map_err(|_| "the transfer never finished after the fence")??;
            assert!(moved, "the transfer admitted at revision 7 commits first");
            tokio::time::timeout(std::time::Duration::from_secs(10), raise)
                .await
                .map_err(|_| "the raise never finished after the transfer")???;
            assert_eq!(stored_floor(&pool, &destination).await?, Some(8));
            let owner: Uuid =
                sqlx::query_scalar("SELECT owner_id FROM proxiima_core.memory WHERE t = $1")
                    .bind(memory.into_inner())
                    .fetch_one(&pool)
                    .await?;
            assert_eq!(owner, destination.into_inner());
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// A write at revision 8 that enabled `stub-fact-embed` for the
    /// destination and has not committed yet, and a transfer into it through
    /// the route of revision 7, the minimum the transfer reads: the transfer
    /// waits for the raise, then refuses as stale, and the series and its
    /// vector stay with the source.
    #[tokio::test]
    async fn a_transfer_behind_a_raise_above_its_revision_moves_nothing()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_transfer_raise_before").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests().clone();
            let (source, destination, memory) = a_transfer_into_a_floor(&pg, &platform, 7).await?;
            let raise = an_open_write_at(&platform, destination, 8).await?;

            let routed_to_none = proxiima_core::embedding::EmbeddingRoute::none()
                .with_revision(7)
                .write_spaces(destination);
            let registry = SpiiceRegistry::new().freeze_or_panic_for_tests();
            let surfaces = proxiima_core::owner_inverse::OwnerSurfaces::for_registry(&registry);
            let permit =
                OwnerWritePermit::transfer_for_tests(source, MemoryKind::Fact, destination);
            let transfer = pg.transfer_to_owner(
                &permit,
                EntityId::Memory(memory),
                destination,
                &surfaces,
                &routed_to_none,
            );
            tokio::pin!(transfer);
            tokio::select! {
                done = &mut transfer => {
                    return Err(format!(
                        "the transfer finished before the raise committed: {done:?}"
                    )
                    .into());
                }
                waited = wait_for_an_advisory_waiter(&pool) => waited?,
            }
            raise.commit().await?;
            let refused = tokio::time::timeout(std::time::Duration::from_secs(10), transfer)
                .await
                .map_err(|_| "the transfer never finished after the raise")?;
            assert!(
                matches!(refused, Err(StorageError::RouteRevisionStale(_))),
                "revision 7 is below the raised minimum: {refused:?}"
            );
            assert_eq!(count_fact_embeddings(&pool, memory).await?, 1);
            let owner: Uuid =
                sqlx::query_scalar("SELECT owner_id FROM proxiima_core.memory WHERE t = $1")
                    .bind(memory.into_inner())
                    .fetch_one(&pool)
                    .await?;
            assert_eq!(owner, source.into_inner());
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// Spaces routed for another Owner are refused where storage admits a
    /// write, before any lock or row: a backfill of Owner A through spaces
    /// Owner B's route named queues nothing, and a restore of A's memory
    /// through them leaves it forgotten.
    #[tokio::test]
    async fn spaces_routed_for_another_owner_are_refused() -> Result<(), Box<dyn std::error::Error>>
    {
        use proxiima_core::storage_ports::MemoryAuthoringPort;

        let (pg, db_name) = fresh_pg("proxiima_spg_spaces_owner").await;
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owner = owner_fixture();
            let permit = owner_fact_write_permit(&owner).await?;
            let memory = pg
                .ingest_fact_atomic(&permit, &fact_draft("owner A's fact"), None)
                .await?
                .memory_id;
            let other = OwnerId::from(proxiima_core::UserId::new(Uuid::now_v7()));
            let foreign = proxiima_core::WriteSpaces::new(other, vec![STUB_SPACE.clone()], None);

            let refused =
                super::super::enqueue_missing_embedding_jobs(pool, &permit, &foreign, 100, &[])
                    .await;
            assert!(
                matches!(refused, Err(StorageError::Internal(_))),
                "{refused:?}"
            );
            assert!(jobs_of(pool, memory.into_inner()).await?.is_empty());

            pg.forget_memory(&permit, memory).await?;
            let refused = pg.restore_memory(&permit, memory, &foreign).await;
            assert!(
                matches!(refused, Err(StorageError::Internal(_))),
                "{refused:?}"
            );
            let forgotten: bool = sqlx::query_scalar(
                "SELECT forgotten_at IS NOT NULL FROM proxiima_core.memory WHERE t = $1",
            )
            .bind(memory.into_inner())
            .fetch_one(pool)
            .await?;
            assert!(forgotten, "the refused restore changed nothing");
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// A writer whose sessions default to `REPEATABLE READ` waits on the
    /// route revision lock while a fence raises the Owner's minimum to 2:
    /// its transaction still reads the raised minimum after the wait and
    /// refuses the revision-1 enqueue.
    #[tokio::test]
    async fn a_write_under_a_snapshot_default_reads_the_raised_minimum()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_floor_isolation").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests().clone();
            let owner = owner_fixture();
            let permit = owner_fact_write_permit(&owner).await?;
            let written = pg
                .ingest_fact_atomic(&permit, &fact_draft("enqueued under a snapshot"), None)
                .await?;
            let snapshot_pool = sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .after_connect(|conn, _| {
                    Box::pin(async move {
                        sqlx::raw_sql("SET default_transaction_isolation = 'repeatable read'")
                            .execute(conn)
                            .await
                            .map(|_| ())
                    })
                })
                .connect_with((*pool.connect_options()).clone())
                .await?;

            let mut fence = platform.begin().await?;
            sqlx::query(
                "SELECT pg_advisory_xact_lock(
                     hashtextextended('proxiima-embedding-route-rev:' || $1::text, 0))",
            )
            .bind(owner.into_inner())
            .execute(&mut *fence)
            .await?;
            sqlx::query(
                "INSERT INTO proxiima_core.embedding_route_revisions (owner_id, min_revision)
                 VALUES ($1, 2)",
            )
            .bind(owner.into_inner())
            .execute(&mut *fence)
            .await?;
            let enqueue_pool = snapshot_pool.clone();
            let enqueue = tokio::spawn(async move {
                super::super::enqueue_missing_embedding_jobs(
                    &enqueue_pool,
                    &permit,
                    &proxiima_core::WriteSpaces::new(owner, vec![STUB_SPACE.clone()], Some(1)),
                    100,
                    &[],
                )
                .await
            });
            wait_for_an_advisory_waiter(&pool).await?;
            fence.commit().await?;
            let enqueued = tokio::time::timeout(std::time::Duration::from_secs(10), enqueue)
                .await
                .map_err(|_| "the enqueue never finished after the fence")??;
            assert!(
                matches!(enqueued, Err(StorageError::RouteRevisionStale(_))),
                "revision 1 is below the raised minimum: {enqueued:?}"
            );
            assert!(
                jobs_of(&pool, written.memory_id.into_inner())
                    .await?
                    .is_empty()
            );

            // The floor read refuses a transaction that is not READ COMMITTED.
            let mut snapshot = snapshot_pool.begin().await?;
            let refused =
                super::super::admit_write_routes_tx(snapshot.as_mut(), &[(owner, Some(2), &[])])
                    .await;
            assert!(
                matches!(refused, Err(StorageError::Internal(_))),
                "{refused:?}"
            );
            snapshot.rollback().await?;
            snapshot_pool.close().await;
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// A single-model reconcile over every Owner, unrevisioned, after Owner
    /// A moved off `stub-fact-embed` (A's minimum is 2): it neither queues
    /// nor reclaims A's work in that space, and still queues Owner B's.
    #[tokio::test]
    async fn an_unrevisioned_global_reconcile_skips_a_fenced_owner()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_global_fenced").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let fenced = owner_fixture();
            let fenced_permit = owner_fact_write_permit(&fenced).await?;
            let claimed = pg
                .ingest_fact_atomic(
                    &fenced_permit,
                    &fact_draft("claimed before the move"),
                    Some("stub-fact-embed"),
                )
                .await?
                .memory_id
                .into_inner();
            claim_pending_embedding_jobs(pool, 1, &[], &[]).await?;
            sqlx::query(
                "UPDATE proxiima_core.embedding_jobs
                    SET claimed_at = now() - make_interval(secs => $2::double precision)
                  WHERE entity_id = $1",
            )
            .bind(claimed)
            .bind(f64::from(u32::try_from(stale_claim_seconds())?) * 2.0)
            .execute(pool)
            .await?;
            let fenced_missing = pg
                .ingest_fact_atomic(&fenced_permit, &fact_draft("written after the move"), None)
                .await?
                .memory_id
                .into_inner();
            super::super::advance_embedding_route_revision(pool, &platform, &fenced, 2, &[])
                .await?;

            let open = OwnerId::from(proxiima_core::UserId::new(Uuid::now_v7()));
            crate::test_fixtures::create_user(pool, open.as_user()).await?;
            let open_missing = pg
                .ingest_fact_atomic(
                    &owner_fact_write_permit(&open).await?,
                    &fact_draft("an unfenced owner's fact"),
                    None,
                )
                .await?
                .memory_id
                .into_inner();

            let outcome =
                reconcile_embeddings(pool, &platform, missing_only(100), stale_claim_seconds())
                    .await?;
            assert_eq!(outcome.enqueued, 1, "{outcome:?}");
            assert_eq!(
                jobs_of(pool, open_missing).await?,
                vec!["pending".to_owned()]
            );
            assert!(jobs_of(pool, fenced_missing).await?.is_empty());
            assert_eq!(
                jobs_of(pool, claimed).await?,
                vec!["processing".to_owned()],
                "the fenced Owner's stale claim is not requeued"
            );
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// A single-model reconcile over every Owner, `--limit 1`, reclaims the
    /// stale claims of five Owners two Owners per transaction: each page
    /// commits before the next takes its route revision locks, so one
    /// transaction never holds a lock per Owner with a stale claim. While
    /// the last page waits on its Owner's route revision lock, the claims of
    /// the first two pages are already back in the queue; a fenced Owner's
    /// claim is skipped on its page, and every other Owner's is reclaimed.
    #[tokio::test]
    async fn a_global_reconcile_reclaims_stale_claims_one_owner_page_at_a_time()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_reclaim_paged").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let mut claimed = Vec::new();
            for index in 0..5 {
                let owner = OwnerId::from(proxiima_core::UserId::new(Uuid::now_v7()));
                crate::test_fixtures::create_user(pool, owner.as_user()).await?;
                let memory = pg
                    .ingest_fact_atomic(
                        &owner_fact_write_permit(&owner).await?,
                        &fact_draft(&format!("claimed by a dead drainer {index}")),
                        Some("stub-fact-embed"),
                    )
                    .await?
                    .memory_id
                    .into_inner();
                claimed.push((owner, memory));
            }
            claimed.sort_by_key(|(owner, _)| owner.into_inner());
            assert_eq!(
                claim_pending_embedding_jobs(pool, 10, &[], &[])
                    .await?
                    .len(),
                5
            );
            sqlx::query(
                "UPDATE proxiima_core.embedding_jobs
                    SET claimed_at = now() - make_interval(secs => $1::double precision)",
            )
            .bind(f64::from(u32::try_from(stale_claim_seconds())?) * 2.0)
            .execute(pool)
            .await?;
            let (fenced, fenced_claim) = claimed[1];
            super::super::advance_embedding_route_revision(pool, &platform, &fenced, 2, &[])
                .await?;
            let (last, last_claim) = claimed[4];

            let mut gate = pool.begin().await?;
            sqlx::query(
                "SELECT pg_advisory_xact_lock(
                     hashtextextended('proxiima-embedding-route-rev:' || $1::text, 0))",
            )
            .bind(last.into_inner())
            .execute(&mut *gate)
            .await?;
            let reconcile =
                super::super::reconcile::reconcile_embeddings_with_reclaim_page_for_tests(
                    &platform,
                    missing_only(1),
                    stale_claim_seconds(),
                    2,
                );
            let observe = async {
                wait_for_an_advisory_waiter(pool).await?;
                for (owner, memory) in &claimed[..4] {
                    let expected = if *owner == fenced {
                        "processing"
                    } else {
                        "pending"
                    };
                    assert_eq!(
                        jobs_of(pool, *memory).await?,
                        vec![expected.to_owned()],
                        "the first two pages committed before the third waits"
                    );
                }
                assert_eq!(
                    jobs_of(pool, last_claim).await?,
                    vec!["processing".to_owned()]
                );
                gate.commit().await?;
                Ok::<(), Box<dyn std::error::Error>>(())
            };
            let (outcome, observed) = tokio::join!(reconcile, observe);
            observed?;
            assert!(
                matches!(outcome?, proxiima_core::ReconcileUntilOutcome::Settled(_)),
                "the pass settles"
            );
            assert_eq!(jobs_of(pool, last_claim).await?, vec!["pending".to_owned()]);
            assert_eq!(
                jobs_of(pool, fenced_claim).await?,
                vec!["processing".to_owned()],
                "the fenced Owner's stale claim is not requeued"
            );
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// Every Owner on `stub-fact-embed` at revision 1, from cache and fresh.
    #[derive(Debug)]
    struct RevisionOneRouter(proxiima_core::embedding::BoundEmbeddingClient);

    #[async_trait::async_trait]
    impl proxiima_core::embedding::EmbeddingRouter for RevisionOneRouter {
        async fn route(
            &self,
            _owner: &OwnerId,
        ) -> Result<
            proxiima_core::embedding::EmbeddingRoute,
            proxiima_core::embedding::EmbeddingRouteError,
        > {
            Ok(proxiima_core::embedding::EmbeddingRoute::current(self.0.clone()).with_revision(1))
        }
    }

    /// Owners A and B both routed to `stub-fact-embed` at revision 1, A's
    /// minimum already 2: the routed maintenance pass skips A, which still
    /// lags after a fresh lookup, and reconciles B.
    #[tokio::test]
    async fn a_routed_reconcile_skips_a_lagging_owner_and_reconciles_the_rest()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_routed_lagging").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let lagging = owner_fixture();
            let lagging_missing = pg
                .ingest_fact_atomic(
                    &owner_fact_write_permit(&lagging).await?,
                    &fact_draft("a lagging owner's fact"),
                    None,
                )
                .await?
                .memory_id
                .into_inner();
            super::super::advance_embedding_route_revision(pool, &platform, &lagging, 2, &[])
                .await?;
            let healthy = OwnerId::from(proxiima_core::UserId::new(Uuid::now_v7()));
            crate::test_fixtures::create_user(pool, healthy.as_user()).await?;
            let healthy_missing = pg
                .ingest_fact_atomic(
                    &owner_fact_write_permit(&healthy).await?,
                    &fact_draft("a healthy owner's fact"),
                    None,
                )
                .await?
                .memory_id
                .into_inner();

            let router = RevisionOneRouter(proxiima_core::embedding::BoundEmbeddingClient::bind(
                Arc::new(RecordingBatchEmbedding {
                    batch_widths: Arc::default(),
                }),
            )?);
            let lock = pg
                .try_embedding_maintenance_lock()
                .await?
                .ok_or("the maintenance lease is free")?;
            let outcome = pg
                .reconcile_embeddings_with_router(
                    &router,
                    EmbeddingReconcileScope::MissingOnly,
                    Some(100),
                    &[],
                    &lock,
                )
                .await?;
            assert_eq!(outcome.enqueued, 1, "{outcome:?}");
            assert_eq!(
                jobs_of(pool, healthy_missing).await?,
                vec!["pending".to_owned()]
            );
            assert!(jobs_of(pool, lagging_missing).await?.is_empty());
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// A reconcile of one named Owner routed at revision 1, after a model
    /// move raised the Owner's minimum to 2, refuses before it reclaims: the
    /// Owner's abandoned claim in the old space stays `processing`.
    #[tokio::test]
    async fn a_stale_named_owner_reconcile_reclaims_no_claim()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_stale_reclaim").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owner = owner_fixture();
            let written = pg
                .ingest_fact_atomic(
                    &owner_fact_write_permit(&owner).await?,
                    &fact_draft("claimed in the old space"),
                    Some("stub-fact-embed"),
                )
                .await?;
            let entity_id = written.memory_id.into_inner();
            claim_pending_embedding_jobs(pool, 1, &[], &[]).await?;
            sqlx::query(
                "UPDATE proxiima_core.embedding_jobs
                    SET claimed_at = now() - make_interval(secs => $2::double precision)
                  WHERE entity_id = $1",
            )
            .bind(entity_id)
            .bind(f64::from(u32::try_from(stale_claim_seconds())?) * 2.0)
            .execute(pool)
            .await?;
            super::super::advance_embedding_route_revision(pool, &platform, &owner, 2, &[]).await?;

            let refused = reconcile_embeddings(
                pool,
                &platform,
                EmbeddingReconcileOptions {
                    owners: Some(std::slice::from_ref(&owner)),
                    route_revision: Some(1),
                    ..missing_only(100)
                },
                stale_claim_seconds(),
            )
            .await;
            assert!(
                matches!(refused, Err(StorageError::RouteRevisionStale(_))),
                "{refused:?}"
            );
            assert_eq!(job_state(pool, entity_id).await?.0, "processing");
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// A purge holds an Owner's route revision lock past the reconcile's
    /// deadline. The deadline is injected when that transaction arms, so
    /// opening the connection does not spend it, and the outcome is read
    /// only once a backend is waiting on the lock. PostgreSQL ends the wait
    /// with its `FATAL` transaction timeout; the reconcile confirms the
    /// backend exited and stops, rather than reporting an unconfirmed
    /// transaction.
    #[tokio::test]
    async fn a_route_lock_wait_past_the_deadline_stops_the_reconcile()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_route_lock_deadline").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owner = owner_fixture();
            seed_uncovered_heads(pool, &owner, 3).await?;
            let mut purge = pool.acquire().await?;
            sqlx::query(
                "SELECT pg_advisory_lock(
                     hashtextextended('proxiima-embedding-route-rev:' || $1::text, 0))",
            )
            .bind(owner.into_inner())
            .execute(&mut *purge)
            .await?;

            let (_sender, stop) = proxiima_core::storage_ports::ReconcileStop::channel();
            let stop =
                stop.with_deadline_from_arm(super::super::reconcile::deadline_budget_from_arm());
            let pool_c = pool.clone();
            let platform_c = platform.clone();
            let task = tokio::spawn(async move {
                super::super::reconcile_embeddings_with_platform_until(
                    &pool_c,
                    &platform_c,
                    missing_only(100),
                    stale_claim_seconds(),
                    &stop,
                    &proxiima_core::storage_ports::ReconcileCursor::default(),
                )
                .await
            });
            crate::test_fixtures::wait_for_route_lock_waiter(pool, owner).await;
            let outcome = task.await.expect("the reconcile task answers")?;
            assert_eq!(
                outcome,
                proxiima_core::ReconcileUntilOutcome::Stopped(
                    proxiima_core::EmbeddingReconcileOutcome::default()
                )
            );
            drop(purge);
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// Coverage routed at revision 1 while a purge holds the Owner's route
    /// revision lock and raises its minimum to 2: the coverage waits for the
    /// purge and refuses, rather than counting the purged space as the
    /// route's.
    #[tokio::test]
    async fn coverage_during_a_purge_refuses_the_route_it_passed()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_coverage_floor").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests().clone();
            let owner = owner_fixture();
            pg.ingest_fact_atomic(
                &owner_fact_write_permit(&owner).await?,
                &fact_draft("queued in the old space"),
                Some("stub-fact-embed"),
            )
            .await?;

            let mut purge = platform.begin().await?;
            sqlx::query(
                "SELECT pg_advisory_xact_lock(
                     hashtextextended('proxiima-embedding-route-rev:' || $1::text, 0))",
            )
            .bind(owner.into_inner())
            .execute(&mut *purge)
            .await?;
            sqlx::query(
                "INSERT INTO proxiima_core.embedding_route_revisions (owner_id, min_revision)
                 VALUES ($1, 2)",
            )
            .bind(owner.into_inner())
            .execute(&mut *purge)
            .await?;
            let (coverage_pool, coverage_platform) = (pool.clone(), platform.clone());
            let coverage = tokio::spawn(async move {
                super::super::embedding_coverage(
                    &coverage_pool,
                    &coverage_platform,
                    &crate::vector_index::StoreVectors::Local,
                    &owner,
                    std::slice::from_ref(&*STUB_SPACE),
                    &[],
                    Some(1),
                )
                .await
            });
            wait_for_an_advisory_waiter(&pool).await?;
            purge.commit().await?;
            let coverage = tokio::time::timeout(std::time::Duration::from_secs(10), coverage)
                .await
                .map_err(|_| "the coverage never finished after the purge")??;
            assert!(
                matches!(coverage, Err(StorageError::RouteRevisionStale(_))),
                "{coverage:?}"
            );
            let current = super::super::embedding_coverage(
                &pool,
                &platform,
                &crate::vector_index::StoreVectors::Local,
                &owner,
                std::slice::from_ref(&*STUB_SPACE),
                &[],
                Some(2),
            )
            .await?;
            assert_eq!(current.len(), 1);
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// `owner`'s counts in `space`, read the way the engine reads them for
    /// a route naming `space`.
    async fn space_counts(
        pg: &crate::PgStorage,
        vectors: &crate::vector_index::StoreVectors,
        owner: &OwnerId,
        space: &EmbeddingSpace,
    ) -> Result<Option<proxiima_core::EmbeddingSpaceCounts>, StorageError> {
        let platform = pg.platform_scope_for_host();
        Ok(super::super::embedding_coverage(
            pg.pool_for_tests(),
            &platform,
            vectors,
            owner,
            &[],
            &[],
            None,
        )
        .await?
        .into_iter()
        .find(|(listed, _)| listed == space)
        .map(|(_, counts)| counts))
    }

    /// Heads and index debt of `owner` and `other`, each row in a space named
    /// for how the coverage reaches it, and one job of `owner`'s.
    // Raw INSERTs on purpose: debt left by moves and erases, set down key by
    // key.
    async fn seed_coverage_debt(
        pool: &sqlx::PgPool,
        owner: OwnerId,
        other: OwnerId,
    ) -> Result<(), sqlx::Error> {
        let [both, moved, plain, second, theirs, gone, queued] =
            std::array::from_fn(|_| Uuid::now_v7());
        for (entity, model, holder) in [
            (both, "both", owner),
            (moved, "moved", owner),
            (plain, "plain", owner),
            (second, "plain", owner),
            (theirs, "theirs", other),
        ] {
            sqlx::query(
                "INSERT INTO proxiima_core.embedding_heads
                     (entity_id, model_id, dim, embedding_version, owner_id)
                 VALUES ($1, $2, 384, 1, $3)",
            )
            .bind(entity)
            .bind(model)
            .bind(holder.into_inner())
            .execute(pool)
            .await?;
        }
        for (entity, model, named) in [
            (both, "both", owner),
            (moved, "moved", other),
            (gone, "gone", owner),
            (theirs, "theirs", other),
        ] {
            sqlx::query(
                "INSERT INTO proxiima_core.vector_index_debt
                     (entity_id, model_id, dim, owner_id, op)
                 VALUES ($1, $2, 384, $3, 'owner')",
            )
            .bind(entity)
            .bind(model)
            .bind(named.into_inner())
            .execute(pool)
            .await?;
        }
        sqlx::query(
            "INSERT INTO proxiima_core.embedding_jobs (entity_id, model_id, dim, owner_id)
             VALUES ($1, 'queued', 384, $2)",
        )
        .bind(queued)
        .bind(owner.into_inner())
        .execute(pool)
        .await?;
        Ok(())
    }

    /// Each space `owner`'s coverage lists, with its heads and index debt.
    async fn heads_and_debt(
        pg: &crate::PgStorage,
        vectors: &crate::vector_index::StoreVectors,
        owner: &OwnerId,
    ) -> Result<Vec<(String, u64, u64)>, StorageError> {
        let platform = pg.platform_scope_for_host();
        let spaces = super::super::embedding_coverage(
            pg.pool_for_tests(),
            &platform,
            vectors,
            owner,
            &[],
            &[],
            None,
        )
        .await?;
        Ok(spaces
            .into_iter()
            .map(|(space, counts)| {
                (
                    space.model_id().to_owned(),
                    counts.heads,
                    counts.vector_index_debt,
                )
            })
            .collect())
    }

    /// The coverage counts an index debt row that names the Owner, one on a
    /// head the Owner holds now though it names another (a moved key), and a
    /// row that is both once; another Owner's debt is not the Owner's, and a
    /// pgvector store owes none.
    #[tokio::test]
    async fn coverage_counts_the_owners_index_debt_once_however_it_is_reached()
    -> Result<(), Box<dyn std::error::Error>> {
        use proxiima_core::storage_ports::InMemoryVectorIndex;

        let (pg, db_name) = fresh_pg("proxiima_spg_coverage_debt").await;
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let [owner, other, empty] =
                [(); 3].map(|()| OwnerId::from(proxiima_core::UserId::new(Uuid::now_v7())));
            for registered in [owner, other, empty] {
                crate::test_fixtures::create_user(pg.pool_for_tests(), registered.as_user())
                    .await?;
            }
            seed_coverage_debt(pg.pool_for_tests(), owner, other).await?;
            let host_index =
                crate::vector_index::StoreVectors::Remote(Arc::new(InMemoryVectorIndex::default()));
            let listed = |spaces: &[(&str, u64, u64)]| {
                spaces
                    .iter()
                    .map(|(model, heads, debt)| ((*model).to_owned(), *heads, *debt))
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                heads_and_debt(&pg, &host_index, &owner).await?,
                listed(&[
                    ("both", 1, 1),
                    ("gone", 0, 1),
                    ("moved", 1, 1),
                    ("plain", 2, 0),
                    ("queued", 0, 0),
                ])
            );
            assert_eq!(
                heads_and_debt(&pg, &crate::vector_index::StoreVectors::Local, &owner).await?,
                listed(&[
                    ("both", 1, 0),
                    ("moved", 1, 0),
                    ("plain", 2, 0),
                    ("queued", 0, 0),
                ])
            );
            assert_eq!(
                heads_and_debt(&pg, &host_index, &other).await?,
                listed(&[("moved", 0, 1), ("theirs", 1, 1)])
            );
            assert_eq!(heads_and_debt(&pg, &host_index, &empty).await?, listed(&[]));
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// A permanently failed job of `memory` in `space`.
    // Raw INSERT on purpose: a permanently failed job, a state a fresh
    // enqueue never writes.
    async fn refused_job(
        pool: &sqlx::PgPool,
        owner: &OwnerId,
        memory: MemoryId,
        space: &EmbeddingSpace,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO proxiima_core.embedding_jobs (entity_id, model_id, owner_id, status, dim)
             VALUES ($1, $2, $3, 'failed_permanent', $4)",
        )
        .bind(memory.into_inner())
        .bind(space.model_id())
        .bind(owner.into_inner())
        .bind(i16::try_from(space.dim().width()).expect("a lane width fits i16"))
        .execute(pool)
        .await
        .map(|_| ())
    }

    /// The cutover readiness counts a refused input once, and only while it
    /// is a live head without a vector: a superseded version's refused job
    /// does not stand in for its successor's missing vector.
    #[tokio::test]
    async fn readiness_counts_only_live_heads_their_provider_refused()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_readiness").await;
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let owner = owner_fixture();
            let pool = pg.pool_for_tests();
            let local = crate::vector_index::StoreVectors::Local;
            let v1 = crate::test_fixtures::TestNote::new("Readiness", "first version")
                .create(&pg, owner)
                .await?;
            refused_job(pool, &owner, v1.memory_id, &STUB_SPACE).await?;
            let v2 = crate::test_fixtures::TestNote::new("Readiness", "second version")
                .handle(v1.handle)
                .create(&pg, owner)
                .await?;

            let counts = space_counts(&pg, &local, &owner, &STUB_SPACE)
                .await?
                .expect("the refused job names the space");
            assert_eq!(
                (
                    counts.embeddable,
                    counts.embedded,
                    counts.failed_permanent,
                    counts.failed_permanent_heads
                ),
                (1, 0, 1, 0),
                "{counts:?}"
            );
            assert!(
                !counts.covers_every_head(),
                "the live head has neither a vector nor a refusal"
            );

            refused_job(pool, &owner, v2.memory_id, &STUB_SPACE).await?;
            let counts = space_counts(&pg, &local, &owner, &STUB_SPACE)
                .await?
                .expect("space");
            assert_eq!(
                (
                    counts.embedded,
                    counts.failed_permanent,
                    counts.failed_permanent_heads
                ),
                (0, 2, 1),
                "{counts:?}"
            );
            assert!(counts.covers_every_head());

            let mut tx = pool.begin().await?;
            insert_memory_embedding(
                &mut tx,
                &owner,
                MemoryKind::Fact,
                v2.memory_id,
                &[stub_vector(padded_embedding([0.1, 0.2, 0.3]))],
            )
            .await?;
            tx.commit().await?;
            let counts = space_counts(&pg, &local, &owner, &STUB_SPACE)
                .await?
                .expect("space");
            assert_eq!(
                (
                    counts.embedded,
                    counts.failed_permanent_heads,
                    counts.heads,
                    counts.vectors
                ),
                (1, 0, 1, 1),
                "an embedded head counts as embedded alone, though its job was refused: {counts:?}"
            );
            assert!(counts.covers_every_head());
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// On a host index a purge leaves the vectors in the index until the
    /// store pays the debt it wrote: the space stays in the coverage until
    /// then. On pgvector the purge deletes the vectors themselves, and the
    /// debt rows its triggers write owe nothing.
    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "the host-index purge and its pgvector counterpart are one comparison"
    )]
    async fn a_purged_space_stays_listed_until_its_host_index_debt_is_paid()
    -> Result<(), Box<dyn std::error::Error>> {
        use proxiima_core::storage_ports::{InMemoryVectorIndex, VectorIndex};

        let index = Arc::new(InMemoryVectorIndex::default());
        let (remote, remote_db) =
            crate::test_fixtures::fresh_pg_host_index("proxiima_spg_purge_debt", index.clone())
                .await;
        let (local, local_db) = fresh_pg("proxiima_spg_purge_local").await;
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let owner = owner_fixture();
            let host_index = crate::vector_index::StoreVectors::Remote(index.clone());
            let old = EmbeddingSpace::new("old-model", EmbeddingDim::D384);
            let note = crate::test_fixtures::TestNote::new("Purge", "an old-space vector")
                .create(&remote, owner)
                .await?;
            sqlx::query(
                "INSERT INTO proxiima_core.embedding_heads
                     (entity_id, model_id, dim, embedding_version, owner_id, vector_generation)
                 VALUES ($1, $2, $3, 1, $4, 1)",
            )
            .bind(note.memory_id.into_inner())
            .bind(old.model_id())
            .bind(i16::try_from(old.dim().width())?)
            .bind(owner.into_inner())
            .execute(remote.pool_for_tests())
            .await?;
            let mut values = vec![0.0; old.dim().width()];
            values[0] = 1.0;
            index
                .put(
                    EmbeddableEntityRef::Memory {
                        kind: MemoryKind::Fact,
                        memory_id: note.memory_id,
                    },
                    owner,
                    1,
                    1,
                    true,
                    &[SpaceVector::new(old.clone(), values)?],
                )
                .await?;
            let indexed = || async { index.entries(None, 10).await.map(|page| page.entries.len()) };

            let platform = remote.platform_scope_for_host();
            super::super::purge_embedding_spaces(
                remote.pool_for_tests(),
                &platform,
                &owner,
                &[],
                100,
                None,
            )
            .await?;
            let counts = space_counts(&remote, &host_index, &owner, &old)
                .await?
                .expect("the index still holds the space's vectors");
            assert_eq!(
                (counts.heads, counts.vectors, counts.vector_index_debt),
                (0, 0, 1),
                "{counts:?}"
            );
            assert!(!counts.is_cleared());
            assert_eq!(
                indexed().await?,
                1,
                "the index keeps the vector until the debt is paid"
            );

            remote.drain_vector_index_debt(100).await?;
            assert_eq!(indexed().await?, 0);
            assert_eq!(
                space_counts(&remote, &host_index, &owner, &old).await?,
                None,
                "a paid space leaves the coverage"
            );

            let note = crate::test_fixtures::TestNote::new("Purge", "a pgvector vector")
                .create(&local, owner)
                .await?;
            let mut tx = local.pool_for_tests().begin().await?;
            insert_memory_embedding(
                &mut tx,
                &owner,
                MemoryKind::Fact,
                note.memory_id,
                &[stub_vector(padded_embedding([0.1, 0.2, 0.3]))],
            )
            .await?;
            tx.commit().await?;
            let platform = local.platform_scope_for_host();
            super::super::purge_embedding_spaces(
                local.pool_for_tests(),
                &platform,
                &owner,
                &[],
                100,
                None,
            )
            .await?;
            let debt: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM proxiima_core.vector_index_debt WHERE owner_id = $1",
            )
            .bind(owner.into_inner())
            .fetch_one(local.pool_for_tests())
            .await?;
            assert!(debt > 0, "the purge's trigger wrote debt on pgvector too");
            assert_eq!(
                space_counts(
                    &local,
                    &crate::vector_index::StoreVectors::Local,
                    &owner,
                    &STUB_SPACE
                )
                .await?,
                None,
                "on pgvector the purged space is gone without a debt drain"
            );
            Ok(())
        }
        .await;
        drop(remote);
        drop(local);
        drop_db(&remote_db).await?;
        drop_db(&local_db).await?;
        result
    }

    /// On a host index a memory transferred into an Owner that moves to its
    /// space keeps its vector, but the index still files it under its old
    /// Owner until the drain pays the owner move: the Owner's search misses
    /// it until then, so readiness waits for that debt.
    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "the unpaid owner move and its payment are one comparison"
    )]
    async fn readiness_waits_for_a_transferred_heads_owner_move_on_a_host_index()
    -> Result<(), Box<dyn std::error::Error>> {
        use proxiima_core::storage_ports::{InMemoryVectorIndex, MemoryReadPort, VectorIndex};
        use proxiima_core::verbs::query::{
            MemorySearchRequest, MemorySearchScope, SearchMode, TagMatch,
        };

        let index = Arc::new(InMemoryVectorIndex::default());
        let (pg, db_name) =
            crate::test_fixtures::fresh_pg_host_index("proxiima_spg_moved_debt", index.clone())
                .await;
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let source = owner_fixture();
            let destination = OwnerId::from(GroupId::new(Uuid::now_v7()));
            let host_index = crate::vector_index::StoreVectors::Remote(index.clone());
            let current = EmbeddingSpace::new("current-model", EmbeddingDim::D768);
            let next = EmbeddingSpace::new("next-model", EmbeddingDim::D384);
            let note = crate::test_fixtures::TestNote::new("Moved", "a next-space vector")
                .create(&pg, source)
                .await?;
            sqlx::query(
                "INSERT INTO proxiima_core.embedding_heads
                     (entity_id, model_id, dim, embedding_version, owner_id, vector_generation)
                 VALUES ($1, $2, $3, 1, $4, 1)",
            )
            .bind(note.memory_id.into_inner())
            .bind(next.model_id())
            .bind(i16::try_from(next.dim().width())?)
            .bind(source.into_inner())
            .execute(pg.pool_for_tests())
            .await?;
            let mut values = vec![0.0; next.dim().width()];
            values[0] = 1.0;
            let query = SpaceVector::new(next.clone(), values)?;
            index
                .put(
                    EmbeddableEntityRef::Memory {
                        kind: MemoryKind::Fact,
                        memory_id: note.memory_id,
                    },
                    source,
                    1,
                    1,
                    true,
                    std::slice::from_ref(&query),
                )
                .await?;

            let registry = SpiiceRegistry::new().freeze_or_panic_for_tests();
            let surfaces = proxiima_core::owner_inverse::OwnerSurfaces::for_registry(&registry);
            let moved = pg
                .transfer_to_owner(
                    &OwnerWritePermit::transfer_for_tests(source, MemoryKind::Fact, destination),
                    EntityId::Memory(note.memory_id),
                    destination,
                    &surfaces,
                    &proxiima_core::WriteSpaces::new(
                        destination,
                        vec![current, next.clone()],
                        None,
                    ),
                )
                .await?;
            assert!(moved);

            let search = || async {
                pg.search_memories(
                    Some(&proxiima_core::test_fixtures::owner_scope_for_tests(&[
                        destination,
                    ])),
                    &MemorySearchRequest {
                        read_owners: vec![destination],
                        tag_match: TagMatch::All,
                        semantic: Some(query.clone()),
                        ..MemorySearchRequest::matching(
                            MemorySearchScope::Owner(destination),
                            "unrelated lexical text".into(),
                            SearchMode::Semantic,
                            10,
                        )
                    },
                    registry.search_projections(),
                )
                .await
                .map(|page| {
                    page.results
                        .into_iter()
                        .map(|hit| hit.memory_id)
                        .collect::<Vec<_>>()
                })
            };

            let owed = space_counts(&pg, &host_index, &destination, &next)
                .await?
                .expect("the moved head lists its space");
            assert_eq!(
                (owed.embeddable, owed.embedded, owed.vector_index_debt),
                (1, 1, 1),
                "{owed:?}"
            );
            assert!(
                !owed.every_head_embedded() && !owed.covers_every_head(),
                "an unpaid owner move is not ready: {owed:?}"
            );
            assert!(
                search().await?.is_empty(),
                "the index still files the vector under its old Owner"
            );

            assert_eq!(pg.drain_vector_index_debt(100).await?, 1);
            let paid = space_counts(&pg, &host_index, &destination, &next)
                .await?
                .expect("the space keeps its head");
            assert_eq!(
                (paid.embeddable, paid.embedded, paid.vector_index_debt),
                (1, 1, 0),
                "{paid:?}"
            );
            assert!(paid.every_head_embedded() && paid.covers_every_head());
            assert_eq!(search().await?, vec![note.memory_id]);
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// A purge routed at revision 1 that read its keep set before revision 2
    /// enabled a space, and reaches the Owner's lock only after a revision-2
    /// write committed there with no fence at 2 between them: the write
    /// raised the minimum to 2 in its own transaction, so the purge refuses
    /// and deletes none of the revision-2 work.
    #[tokio::test]
    async fn a_write_at_a_newer_revision_keeps_a_lagging_purge_off_its_work()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_write_raises_floor").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests().clone();
            let owner = owner_fixture();
            let permit = owner_fact_write_permit(&owner).await?;
            let embedded = pg
                .ingest_fact_atomic(&permit, &fact_draft("embedded at revision 2"), None)
                .await?
                .memory_id;
            let queued = pg
                .ingest_fact_atomic(&permit, &fact_draft("queued at revision 2"), None)
                .await?
                .memory_id;
            super::super::advance_embedding_route_revision(&pool, &platform, &owner, 1, &[])
                .await?;
            let floor = || async {
                sqlx::query_scalar::<_, Option<i64>>(
                    "SELECT min_revision FROM proxiima_core.embedding_route_revisions
                      WHERE owner_id = $1",
                )
                .bind(owner.into_inner())
                .fetch_one(&pool)
                .await
            };
            assert_eq!(floor().await?, Some(1));

            let vectors = [stub_vector(padded_embedding([0.1, 0.2, 0.3]))];
            pg.insert_embeddings(&[EmbeddingWrite {
                owner: &owner,
                entity: EmbeddableEntityRef::Memory {
                    kind: MemoryKind::Fact,
                    memory_id: embedded,
                },
                vectors: &vectors,
                route_revision: Some(2),
                proof: EmbeddingWriteProof::for_direct_write_for_tests(),
            }])
            .await?;
            assert_eq!(floor().await?, Some(2), "the revision-2 write raised it");
            super::super::enqueue_missing_embedding_jobs(
                &pool,
                &permit,
                &proxiima_core::WriteSpaces::new(owner, vec![STUB_SPACE.clone()], Some(2)),
                100,
                &[],
            )
            .await?;
            let queued_jobs = jobs_of(&pool, queued.into_inner()).await?;
            assert_eq!(queued_jobs, vec!["pending".to_owned()]);

            let revision_one_keep = [EmbeddingSpace::new("old-model", EmbeddingDim::D384)];
            let refused = super::super::purge_embedding_spaces(
                &pool,
                &platform,
                &owner,
                &revision_one_keep,
                100,
                Some(1),
            )
            .await;
            assert!(
                matches!(refused, Err(StorageError::RouteRevisionStale(_))),
                "{refused:?}"
            );
            assert_eq!(count_fact_embeddings(&pool, embedded).await?, 1);
            assert_eq!(jobs_of(&pool, queued.into_inner()).await?, queued_jobs);
            assert_eq!(floor().await?, Some(2));

            let stale = pg
                .insert_embeddings(&[EmbeddingWrite {
                    owner: &owner,
                    entity: EmbeddableEntityRef::Memory {
                        kind: MemoryKind::Fact,
                        memory_id: queued,
                    },
                    vectors: &vectors,
                    route_revision: Some(1),
                    proof: EmbeddingWriteProof::for_direct_write_for_tests(),
                }])
                .await;
            assert!(
                matches!(stale, Err(StorageError::RouteRevisionStale(_))),
                "{stale:?}"
            );
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// Wait until `count` backends of this database wait on a heavyweight
    /// lock: an advisory lock, a row or a table.
    async fn wait_for_lock_waiters(
        pool: &sqlx::PgPool,
        count: i64,
    ) -> Result<(), Box<dyn std::error::Error>> {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let waiting: i64 = sqlx::query_scalar(
                    "SELECT count(*)::bigint FROM pg_stat_activity
                      WHERE datname = current_database() AND wait_event_type = 'Lock'",
                )
                .fetch_one(pool)
                .await?;
                if waiting >= count {
                    return Ok::<(), sqlx::Error>(());
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| format!("fewer than {count} backends waited on a lock"))??;
        Ok(())
    }

    /// A fence routed through a gateway that lags the stored minimum is
    /// refused and raises nothing, and one at the minimum is admitted.
    #[tokio::test]
    async fn a_fence_below_the_stored_minimum_is_refused() -> Result<(), Box<dyn std::error::Error>>
    {
        let (pg, db_name) = fresh_pg("proxiima_spg_fence_below_floor").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owner = owner_fixture();
            assert_eq!(
                super::super::advance_embedding_route_revision(pool, &platform, &owner, 8, &[])
                    .await?,
                8
            );
            let refused =
                super::super::advance_embedding_route_revision(pool, &platform, &owner, 7, &[])
                    .await;
            assert!(
                matches!(refused, Err(StorageError::RouteRevisionStale(_))),
                "{refused:?}"
            );
            assert_eq!(stored_floor(pool, &owner).await?, Some(8));
            assert_eq!(
                super::super::advance_embedding_route_revision(pool, &platform, &owner, 8, &[])
                    .await?,
                8
            );
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// Two writes at revision 2 read the minimum at 1; the second waits on
    /// the floor-write lock behind the first's raise and, once that commits,
    /// finds the minimum at its revision and leaves the row unwritten.
    #[tokio::test]
    async fn a_write_behind_a_raise_to_its_revision_leaves_the_floor_row_unwritten()
    -> Result<(), Box<dyn std::error::Error>> {
        const ROW_VERSION: &str = "SELECT xmin::text FROM proxiima_core.embedding_route_revisions
                                    WHERE owner_id = $1";
        let (pg, db_name) = fresh_pg("proxiima_spg_floor_no_rewrite").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests().clone();
            let owner = owner_fixture();
            super::super::advance_embedding_route_revision(&pool, &platform, &owner, 1, &[])
                .await?;

            let mut first = platform.begin().await?;
            super::super::admit_write_routes_tx(first.as_mut(), &[(owner, Some(2), &[])])
                .await?
                .persist(first.as_mut())
                .await?;
            // The version the first write leaves, read before the second can
            // write after it.
            let raised: String = sqlx::query_scalar(ROW_VERSION)
                .bind(owner.into_inner())
                .fetch_one(&mut *first)
                .await?;
            let second_platform = platform.clone();
            let second = tokio::spawn(async move {
                let mut tx = second_platform.begin().await?;
                super::super::admit_write_routes_tx(tx.as_mut(), &[(owner, Some(2), &[])])
                    .await?
                    .persist(tx.as_mut())
                    .await?;
                tx.commit().await.map_err(crate::error::map_err)
            });
            wait_for_an_advisory_waiter(&pool).await?;
            first.commit().await?;
            tokio::time::timeout(std::time::Duration::from_secs(10), second)
                .await
                .map_err(|_| "the second write never finished")???;
            assert_eq!(stored_floor(&pool, &owner).await?, Some(2));
            let kept: String = sqlx::query_scalar(ROW_VERSION)
                .bind(owner.into_inner())
                .fetch_one(&pool)
                .await?;
            assert_eq!(
                kept, raised,
                "the second write rewrote a minimum already at its revision"
            );
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// A vector read admitted at revision 1 holds the minimum there until it
    /// ends: an ordinary write at revision 2 waits to raise it. A read at
    /// revision 2 that comes while a write at revision 3 holds its raise
    /// waits for it, and once the raise commits refuses as stale.
    #[tokio::test]
    async fn an_admitted_vector_read_keeps_the_minimum_until_it_ends()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_read_holds_floor").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests().clone();
            let owner = owner_fixture();
            super::super::advance_embedding_route_revision(&pool, &platform, &owner, 1, &[])
                .await?;
            let raise_to = |revision: u64| {
                let platform = platform.clone();
                tokio::spawn(async move {
                    let mut tx = platform.begin().await?;
                    super::super::admit_write_routes_tx(
                        tx.as_mut(),
                        &[(owner, Some(revision), &[])],
                    )
                    .await?
                    .persist(tx.as_mut())
                    .await?;
                    tx.commit().await.map_err(crate::error::map_err)
                })
            };

            let mut read = platform.begin().await?;
            super::super::admit_read_routes_tx(read.as_mut(), &[(owner, Some(1))]).await?;
            let mut write = raise_to(2);
            tokio::select! {
                waited = wait_for_an_advisory_waiter(&pool) => waited?,
                written = &mut write => {
                    written??;
                    return Err("a write raised the minimum under an admitted read".into());
                }
            }
            read.commit().await?;
            tokio::time::timeout(std::time::Duration::from_secs(10), write)
                .await
                .map_err(|_| "the write never finished")???;
            assert_eq!(stored_floor(&pool, &owner).await?, Some(2));

            let mut raising = platform.begin().await?;
            let raise =
                super::super::admit_write_routes_tx(raising.as_mut(), &[(owner, Some(3), &[])])
                    .await?;
            raise.persist(raising.as_mut()).await?;
            let mut stale = tokio::spawn({
                let platform = platform.clone();
                async move {
                    let mut tx = platform.begin().await?;
                    super::super::admit_read_routes_tx(tx.as_mut(), &[(owner, Some(2))]).await
                }
            });
            tokio::select! {
                waited = wait_for_an_advisory_waiter(&pool) => waited?,
                read = &mut stale => {
                    read??;
                    return Err("a read was admitted below an uncommitted raise".into());
                }
            }
            raising.commit().await?;
            let refused = tokio::time::timeout(std::time::Duration::from_secs(10), stale)
                .await
                .map_err(|_| "the read never finished")??;
            assert!(
                matches!(refused, Err(StorageError::RouteRevisionStale(_))),
                "{refused:?}"
            );
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// Two reconciles of one Owner, in a space missing head B and covering
    /// head A and in one missing A and covering B, each still enqueue the
    /// missing head first, and lock the two memory rows in id order: started
    /// while another transaction holds B, both finish once it ends, where
    /// locking missing-first would lock the rows in opposite orders and
    /// deadlock.
    #[tokio::test]
    async fn reconciles_of_two_spaces_lock_their_heads_in_id_order()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_reconcile_lock_order").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests().clone();
            let owner = owner_fixture();
            let a = crate::test_fixtures::TestNote::new("A", "first")
                .create(&pg, owner)
                .await?
                .memory_id
                .into_inner();
            let b = crate::test_fixtures::TestNote::new("B", "second")
                .create(&pg, owner)
                .await?
                .memory_id
                .into_inner();
            assert!(a < b);
            let x: &'static EmbeddingSpace = Box::leak(Box::new(EmbeddingSpace::new(
                "space-x",
                EmbeddingDim::D1024,
            )));
            let y: &'static EmbeddingSpace = Box::leak(Box::new(EmbeddingSpace::new(
                "space-y",
                EmbeddingDim::D1024,
            )));
            for (covered, space) in [(a, x), (b, y)] {
                sqlx::query(
                    "INSERT INTO proxiima_core.embedding_heads
                         (entity_id, model_id, dim, embedding_version, owner_id, vector_generation)
                     VALUES ($1, $2, $3, 1, $4, 1)",
                )
                .bind(covered)
                .bind(space.model_id())
                .bind(i16::try_from(space.dim().width())?)
                .bind(owner.into_inner())
                .execute(&pool)
                .await?;
            }
            let owners = [owner];
            reconcile_embeddings(
                &pool,
                &platform,
                EmbeddingReconcileOptions {
                    owners: Some(&owners),
                    limit: Some(1),
                    ..include_stale_over_two(x)
                },
                stale_claim_seconds(),
            )
            .await?;
            assert_eq!(
                jobs_of(&pool, b).await?,
                vec!["pending".to_owned()],
                "the missing head goes first"
            );
            assert!(jobs_of(&pool, a).await?.is_empty());
            sqlx::query("DELETE FROM proxiima_core.embedding_jobs")
                .execute(&pool)
                .await?;

            let mut blocker = pool.begin().await?;
            sqlx::query("SELECT 1 FROM proxiima_core.memory WHERE t = $1 FOR UPDATE")
                .bind(b)
                .execute(&mut *blocker)
                .await?;
            let run = |space: &'static EmbeddingSpace| {
                let (pool, platform) = (pool.clone(), platform.clone());
                let owners = [owner];
                tokio::spawn(async move {
                    reconcile_embeddings(
                        &pool,
                        &platform,
                        EmbeddingReconcileOptions {
                            owners: Some(&owners),
                            ..include_stale_over_two(space)
                        },
                        stale_claim_seconds(),
                    )
                    .await
                })
            };
            let in_x = run(x);
            wait_for_lock_waiters(&pool, 1).await?;
            let in_y = run(y);
            wait_for_lock_waiters(&pool, 2).await?;
            blocker.rollback().await?;
            for (space, reconcile) in [("x", in_x), ("y", in_y)] {
                let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), reconcile)
                    .await
                    .map_err(|_| format!("the reconcile of space {space} never finished"))??;
                let enqueued = outcome.map(|outcome| outcome.enqueued);
                assert!(matches!(enqueued, Ok(2)), "space {space}: {enqueued:?}");
            }
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// A bounded `IncludeStale` reconcile of `space` over two heads.
    fn include_stale_over_two(
        space: &'static EmbeddingSpace,
    ) -> EmbeddingReconcileOptions<'static> {
        EmbeddingReconcileOptions {
            space,
            owners: None,
            scope: EmbeddingReconcileScope::IncludeStale,
            limit: Some(2),
            route_revision: None,
            non_embeddable_schemas: &[],
        }
    }

    /// A coverage check at revision 1 reads its minimum and its counts in one
    /// snapshot. A write at revision 2 that queues a job in a newly routed
    /// space commits while the coverage statement waits: the check then
    /// refuses with the raised minimum, and never lists the new space under
    /// the revision-1 route.
    #[tokio::test]
    async fn coverage_reads_its_minimum_and_counts_in_one_snapshot()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_coverage_snapshot").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests().clone();
            let owner = owner_fixture();
            let permit = owner_fact_write_permit(&owner).await?;
            pg.ingest_fact_atomic(&permit, &fact_draft("moving"), None)
                .await?;
            super::super::advance_embedding_route_revision(&pool, &platform, &owner, 1, &[])
                .await?;
            let next = EmbeddingSpace::new("next-model", EmbeddingDim::D1024);

            // Only the counts read this table: the coverage waits on it
            // after its route lock and before its statement's snapshot.
            let mut blocker = pool.begin().await?;
            sqlx::query("LOCK TABLE proxiima_core.vector_index_debt IN ACCESS EXCLUSIVE MODE")
                .execute(&mut *blocker)
                .await?;
            let (coverage_pool, coverage_platform) = (pool.clone(), platform.clone());
            let coverage = tokio::spawn(async move {
                super::super::embedding_coverage(
                    &coverage_pool,
                    &coverage_platform,
                    &crate::vector_index::StoreVectors::Local,
                    &owner,
                    std::slice::from_ref(&*STUB_SPACE),
                    &[],
                    Some(1),
                )
                .await
            });
            wait_for_lock_waiters(&pool, 1).await?;
            let queued = super::super::enqueue_missing_embedding_jobs(
                &pool,
                &permit,
                &proxiima_core::WriteSpaces::new(owner, vec![next.clone()], Some(2)),
                100,
                &[],
            )
            .await?;
            assert_eq!(queued, 1);
            blocker.rollback().await?;
            let counted = tokio::time::timeout(std::time::Duration::from_secs(10), coverage)
                .await
                .map_err(|_| "the coverage never finished")??;
            match counted {
                Err(StorageError::RouteRevisionStale(_)) => {}
                Ok(rows) => assert!(
                    rows.iter().all(|(space, _)| space != &next),
                    "the revision-2 space counted under the revision-1 route: {rows:?}"
                ),
                Err(other) => return Err(other.into()),
            }
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// A purge batch at revision 2 that waits on a locked job and key while
    /// a fence at revision 3 queues behind its route lock commits whole: it
    /// answers what it deleted, or fails having deleted nothing, never a
    /// refusal after deleting.
    #[tokio::test]
    async fn a_purge_batch_commits_whole_while_a_fence_queues_behind_it()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_purge_whole").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests().clone();
            let owner = owner_with_embedding_state(&pg, &platform).await?;
            let before = embedding_state_rows(&pool, &owner).await?;
            assert_eq!(before, 3, "one vector, its head and one queued job");
            let keys: Vec<(Uuid, String, i16)> = sqlx::query_as(
                "SELECT entity_id, model_id, dim FROM proxiima_core.embedding_heads
                  WHERE owner_id = $1",
            )
            .bind(owner.into_inner())
            .fetch_all(&pool)
            .await?;

            let mut blocker = pool.begin().await?;
            sqlx::query(
                "SELECT 1 FROM proxiima_core.embedding_jobs WHERE owner_id = $1 FOR UPDATE",
            )
            .bind(owner.into_inner())
            .execute(&mut *blocker)
            .await?;
            super::super::lock_embedding_keys_batch(&mut blocker, &keys).await?;
            let (purge_pool, purge_platform) = (pool.clone(), platform.clone());
            let purge = tokio::spawn(async move {
                super::super::purge_embedding_spaces(
                    &purge_pool,
                    &purge_platform,
                    &owner,
                    &[],
                    100,
                    Some(2),
                )
                .await
            });
            wait_for_lock_waiters(&pool, 1).await?;
            let (fence_pool, fence_platform) = (pool.clone(), platform.clone());
            let fence = tokio::spawn(async move {
                super::super::advance_embedding_route_revision(
                    &fence_pool,
                    &fence_platform,
                    &owner,
                    3,
                    &[],
                )
                .await
            });
            wait_for_lock_waiters(&pool, 2).await?;
            blocker.rollback().await?;
            let purged = tokio::time::timeout(std::time::Duration::from_secs(10), purge)
                .await
                .map_err(|_| "the purge never finished")??;
            let fenced = tokio::time::timeout(std::time::Duration::from_secs(10), fence)
                .await
                .map_err(|_| "the fence never finished")??;
            assert_eq!(fenced?, 3);
            let left = embedding_state_rows(&pool, &owner).await?;
            match purged {
                Ok(outcome) => assert_eq!(
                    i64::try_from(outcome.vectors + outcome.heads + outcome.jobs)?,
                    before - left,
                    "{outcome:?}"
                ),
                Err(err) => assert_eq!(left, before, "a refused batch deleted rows: {err:?}"),
            }
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// `owner`'s retired spaces, as stored; none without a row.
    async fn retired_models(
        pool: &sqlx::PgPool,
        owner: &OwnerId,
    ) -> Result<Vec<String>, sqlx::Error> {
        Ok(sqlx::query_scalar(
            "SELECT retired_model_ids FROM proxiima_core.embedding_route_revisions
              WHERE owner_id = $1",
        )
        .bind(owner.into_inner())
        .fetch_optional(pool)
        .await?
        .unwrap_or_default())
    }

    /// An Owner whose claim in the stub space a purge through a route read
    /// at `revision` that names no space kept `processing`: the stub space is
    /// retired.
    async fn owner_with_a_retired_claim(
        pg: &crate::PgStorage,
        platform: &crate::PgPlatformScope,
        revision: Option<u64>,
    ) -> Result<OwnerId, Box<dyn std::error::Error>> {
        let owner = owner_fixture();
        let permit = owner_fact_write_permit(&owner).await?;
        pg.ingest_fact_atomic(&permit, &fact_draft("claimed"), Some("stub-fact-embed"))
            .await?;
        claim_pending_embedding_jobs(pg.pool_for_tests(), 1, &[], &[]).await?;
        super::super::purge_embedding_spaces(
            pg.pool_for_tests(),
            platform,
            &owner,
            &[],
            100,
            revision,
        )
        .await?;
        assert_eq!(
            retired_models(pg.pool_for_tests(), &owner).await?,
            ["stub-fact-embed"]
        );
        Ok(owner)
    }

    /// A note of `owner` written through a route read at `revision` that
    /// names `spaces`.
    async fn routed_note(
        pg: &crate::PgStorage,
        owner: &OwnerId,
        spaces: Vec<EmbeddingSpace>,
        revision: Option<u64>,
    ) -> Result<proxiima_core::verbs::fact_ingest::FactIngestOutcome, StorageError> {
        let mut draft = fact_draft("routed");
        draft.schema_id = SchemaId::new("core/agent-note-v1".into());
        let spaces = proxiima_core::WriteSpaces::new(*owner, spaces, revision);
        ingest_note_fact(pg, owner, &draft, &spaces, "routed", "routed").await
    }

    /// A purge at revision 2 keeps a claim in the space it retires, and the
    /// Owner's route moves back to that space at revision 3 with no fence
    /// yet. A write routed at revision 1 is refused and leaves the space
    /// retired; one at revision 2 in another space holds the floor-write lock
    /// only shared and leaves the row unwritten; one at revision 3 naming the space routes
    /// it again, so an evolution queues there.
    #[tokio::test]
    async fn a_write_above_a_purge_routes_its_retired_space_again()
    -> Result<(), Box<dyn std::error::Error>> {
        const ROW_VERSION: &str = "SELECT xmin::text FROM proxiima_core.embedding_route_revisions
                                    WHERE owner_id = $1";
        let (pg, db_name) = fresh_pg("proxiima_spg_retired_write").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owner = owner_with_a_retired_claim(&pg, &platform, Some(2)).await?;
            let other = EmbeddingSpace::new("other-embed", EmbeddingDim::D1024);

            let stale = routed_note(&pg, &owner, vec![STUB_SPACE.clone()], Some(1)).await;
            assert!(
                matches!(stale, Err(StorageError::RouteRevisionStale(_))),
                "{stale:?}"
            );
            assert_eq!(retired_models(pool, &owner).await?, ["stub-fact-embed"]);

            let before: String = sqlx::query_scalar(ROW_VERSION)
                .bind(owner.into_inner())
                .fetch_one(pool)
                .await?;
            routed_note(&pg, &owner, vec![other.clone()], Some(2)).await?;
            let after: String = sqlx::query_scalar(ROW_VERSION)
                .bind(owner.into_inner())
                .fetch_one(pool)
                .await?;
            assert_eq!(after, before, "a write in no retired space rewrote the row");

            routed_note(&pg, &owner, vec![other, STUB_SPACE.clone()], Some(3)).await?;
            assert!(retired_models(pool, &owner).await?.is_empty());
            assert_eq!(stored_floor(pool, &owner).await?, Some(3));
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// A purge through an unrevisioned route keeps a claim in the space it
    /// retires; a write through an unrevisioned route naming the space again
    /// routes it again and sets no minimum.
    #[tokio::test]
    async fn an_unrevisioned_write_routes_a_retired_space_again()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_retired_unrevisioned").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owner = owner_with_a_retired_claim(&pg, &platform, None).await?;
            routed_note(&pg, &owner, vec![STUB_SPACE.clone()], None).await?;
            assert!(retired_models(pool, &owner).await?.is_empty());
            let floor: Option<i64> = sqlx::query_scalar(
                "SELECT min_revision FROM proxiima_core.embedding_route_revisions
                  WHERE owner_id = $1",
            )
            .bind(owner.into_inner())
            .fetch_one(pool)
            .await?;
            assert_eq!(floor, None);
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// A write session that already holds locks takes the Owner's
    /// floor-write lock for a write that routes a retired space again
    /// without waiting: held by another transaction, the write is retryable
    /// and the space stays retired; free, the lock is taken, the write's own
    /// admission then answers the space routed again, and the space is
    /// routed again once the write persists it.
    #[tokio::test]
    async fn a_session_routes_a_retired_space_again_without_waiting()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_retired_session").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owner = owner_with_a_retired_claim(&pg, &platform, Some(2)).await?;
            let spaces = proxiima_core::WriteSpaces::new(owner, vec![STUB_SPACE.clone()], Some(2));

            let mut holder = platform.begin().await?;
            sqlx::query(
                "SELECT pg_advisory_xact_lock(
                     hashtextextended('proxiima-embedding-route-floor:' || $1::text, 0))",
            )
            .bind(owner.into_inner())
            .execute(&mut *holder)
            .await?;
            let mut session = platform.begin().await?;
            super::super::hold_route_revision_tx(session.as_mut(), &owner).await?;
            let refused = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                super::super::admit_held_route_tx(session.as_mut(), &owner, &spaces),
            )
            .await
            .map_err(|_| "the session waited on the floor-write lock")?;
            assert!(
                matches!(refused, Err(StorageError::Retryable(_))),
                "{refused:?}"
            );
            session.rollback().await?;
            holder.rollback().await?;
            assert_eq!(retired_models(pool, &owner).await?, ["stub-fact-embed"]);

            let mut session = platform.begin().await?;
            super::super::hold_route_revision_tx(session.as_mut(), &owner).await?;
            let admission =
                super::super::admit_held_route_tx(session.as_mut(), &owner, &spaces).await?;
            admission.persist(session.as_mut()).await?;
            session.commit().await?;
            assert!(retired_models(pool, &owner).await?.is_empty());
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// A purge batch whose limit leaves heads in a space outside its route,
    /// with no job left there, retires the space, so an evolution between
    /// batches queues nothing there; the batch that deletes the last head
    /// leaves no space retired.
    #[tokio::test]
    async fn a_purge_retires_a_space_its_heads_hold_and_the_last_batch_prunes_it()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_retired_heads").await;
        let platform = pg.platform_scope_for_host();
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let pool = pg.pool_for_tests();
            let owner = owner_fixture();
            let permit = owner_fact_write_permit(&owner).await?;
            for label in ["first", "second"] {
                pg.ingest_fact_atomic(&permit, &fact_draft(label), Some("stub-fact-embed"))
                    .await?;
            }
            for claim in claim_pending_embedding_jobs(pool, 2, &[], &[]).await? {
                insert_claimed_fact_embedding(&pg, &claim, [0.1, 0.2, 0.3]).await?;
            }

            let first =
                super::super::purge_embedding_spaces(pool, &platform, &owner, &[], 1, Some(1))
                    .await?;
            assert_eq!((first.jobs, first.heads), (0, 1));
            assert_eq!(retired_models(pool, &owner).await?, ["stub-fact-embed"]);

            let last =
                super::super::purge_embedding_spaces(pool, &platform, &owner, &[], 1, Some(1))
                    .await?;
            assert_eq!((last.jobs, last.heads), (0, 1));
            assert!(retired_models(pool, &owner).await?.is_empty());
            assert_eq!(stored_floor(pool, &owner).await?, Some(1));
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }

    /// When the platform pool is saturated, the stop-aware batched floor read
    /// stops at the caller's deadline instead of waiting for `acquire_timeout`
    /// or surfacing a pool-timeout error.
    #[tokio::test]
    async fn batched_floor_read_stops_at_deadline_when_platform_pool_is_saturated()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pg, db_name) = fresh_pg("proxiima_spg_floor_read_stop").await;
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let (_runtime_url, platform_url) =
                proxiima_pg_testkit::split_role_urls(&db_name).await?;
            let acquire_timeout = std::time::Duration::from_secs(2);
            let pool_config = crate::PgPoolConfig {
                max_connections: 2,
                acquire_timeout,
                ..crate::PgPoolConfig::default()
            };
            let platform_pool = pool_config.connect_lazy(&platform_url)?;
            let platform =
                crate::PgPlatformScope::new(platform_pool.clone(), &["proxiima_core"]).await?;

            let mut held = Vec::with_capacity(2);
            for _ in 0..2 {
                held.push(platform_pool.acquire().await?);
            }

            let owner = owner_fixture();
            let (_stop_tx, stop) = proxiima_core::storage_ports::ReconcileStop::channel();
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(150);
            let stop = stop.with_deadline(deadline);

            let started = std::time::Instant::now();
            let outcome = super::super::embedding_route_min_revisions_until(
                pg.pool_for_tests(),
                &platform,
                &[owner],
                &stop,
            )
            .await?;
            let elapsed = started.elapsed();
            drop(held);

            assert_eq!(outcome, proxiima_core::RouteFloorsUntilOutcome::Stopped);
            assert!(
                elapsed < acquire_timeout,
                "floor read waited past deadline into acquire timeout: {elapsed:?}"
            );
            Ok(())
        }
        .await;
        drop(pg);
        drop_db(&db_name).await?;
        result
    }
}
