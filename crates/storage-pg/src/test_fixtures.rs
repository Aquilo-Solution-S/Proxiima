use proxiima_core::StorageError;
use std::sync::Arc;

use proxiima_storage_pg::{
    PgPlatformScope, PgPoolConfig, PgStorage, PgTuning, VectorStorage, core_migrator_for,
};

use proxiima_core::storage_ports::{FactIngestPort, OwnerWritePermit};
use proxiima_core::verbs::fact_ingest::{FactIngestOutcome, FactWriteCommand};
use proxiima_core::{
    EdgeEndpoint, GroupId, MemoryId, MemoryKind, OwnerId, Relation, Role, SchemaId, SchemaVersion,
    UserId, memory_store_number, new_memory_uuid,
};
use proxiima_pg_testkit::{
    DbGuard, FNV_OFFSET_BASIS, TemplateFamily, create_db_from_template,
    create_named_db_from_template, db_url, drop_db, ensure_template, ensure_template_in,
    fnv1a64_extend, split_role_urls, split_role_urls_without_pgvector,
};
use sqlx::Connection;
use uuid::Uuid;

/// The test roles for `database`; a host-index database gets no `vector`
/// extension.
async fn roles_for(
    database: &str,
    vectors: VectorStorage,
) -> Result<(String, String), sqlx::Error> {
    match vectors {
        VectorStorage::Local => split_role_urls(database).await,
        VectorStorage::HostIndex => split_role_urls_without_pgvector(database).await,
    }
}

/// The host-index kind's templates are a family of their own: a template
/// build drops the idle templates of its family, and the two kinds must not
/// evict each other's.
fn host_index_family() -> TemplateFamily {
    TemplateFamily::new("proxiima_tmpl_corehi_").expect("a valid template family")
}

/// What the template of this store kind is a function of: its migrations, its
/// definitions and the release.
fn core_template_hash(vectors: VectorStorage) -> u64 {
    let mut hash = FNV_OFFSET_BASIS;
    for migration in core_migrator_for(vectors).iter() {
        hash = fnv1a64_extend(hash, &migration.version.to_be_bytes());
        hash = fnv1a64_extend(hash, migration.checksum.as_ref());
    }
    hash = fnv1a64_extend(
        hash,
        proxiima_storage_pg::definitions::checksum_hex(vectors).as_bytes(),
    );
    fnv1a64_extend(hash, proxiima_core::RELEASE_VERSION.as_bytes())
}

#[must_use]
pub fn core_template_name(vectors: VectorStorage) -> String {
    let hash = core_template_hash(vectors);
    match vectors {
        VectorStorage::Local => format!("proxiima_tmpl_core_{hash:016x}"),
        VectorStorage::HostIndex => host_index_family().template_name(hash),
    }
}

/// Build the full core schema template once per migration set.
///
/// # Errors
///
/// Returns admin connection, template build, or migration errors.
pub async fn ensure_core_template(vectors: VectorStorage) -> Result<String, sqlx::Error> {
    let template = core_template_name(vectors);
    let build = |pool: sqlx::PgPool| async move {
        let database: String = sqlx::query_scalar("SELECT current_database()")
            .fetch_one(&pool)
            .await?;
        let (_runtime_url, platform_url) = roles_for(&database, vectors).await?;
        pool.close().await;
        let mut connection = sqlx::PgConnection::connect(&platform_url).await?;
        let session = proxiima_storage_pg::PgMigrationSession::begin(&mut connection)
            .await
            .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
        let session = session
            .run_core_schema(proxiima_storage_pg::MissingMigrationPolicy::Reject, vectors)
            .await
            .map_err(|refused| sqlx::Error::Protocol(refused.into_error().to_string()))?;
        session.commit().await
    };
    match vectors {
        VectorStorage::Local => ensure_template(&template, build).await?,
        VectorStorage::HostIndex => {
            ensure_template_in(&host_index_family(), core_template_hash(vectors), build)
                .await?
                .release()
                .await?;
        }
    }
    Ok(template)
}

/// Turn a store freshly installed from this tree into one at the previous
/// head, the shape [`crate::PgMigrationSession::run_core_migrations`] adopts: the column the
/// baseline dropped and the type a later migration dropped are back, the
/// post-baseline confidence constraint, `embedding_jobs.retry_position`
/// column/index changes, the Goal edit key space, the Goal evidence cleared
/// mark, the Goal prerequisites, each Goal version's change record and
/// follow-up, the mark of a forgotten Goal, the memory `via` index, the turns' conversation index, an
/// upload receipt's `not_carried` disposition and reuse mark, the purge queue's import
/// lease and drain claim are absent, and the ledger is the previous head's, with its pgvector row
/// when `vectors` is [`VectorStorage::Local`]. `pool` connects as the store's
/// migration role.
///
/// # Errors
///
/// The database refusal of a statement.
#[allow(
    clippy::too_many_lines,
    reason = "one transaction undoing each post-baseline change in turn"
)]
pub async fn stage_previous_head(
    pool: &sqlx::PgPool,
    vectors: VectorStorage,
) -> Result<(), sqlx::Error> {
    let mut transaction = pool.begin().await?;
    sqlx::query(
        "ALTER TABLE proxiima_core.delegated_authority_grants
             ADD COLUMN auth_epoch bigint NOT NULL DEFAULT 0",
    )
    .execute(&mut *transaction)
    .await?;
    sqlx::query(
        "CREATE TYPE proxiima_core.access_ceiling AS ENUM
             ('none', 'fact', 'abstraction', 'perspective', 'goal')",
    )
    .execute(&mut *transaction)
    .await?;
    sqlx::query(
        "ALTER TABLE proxiima_core.interpretation_v1
             DROP CONSTRAINT interpretation_v1_confidence_chk",
    )
    .execute(&mut *transaction)
    .await?;
    sqlx::query("DROP INDEX proxiima_core.embedding_jobs_pending_claim_idx")
        .execute(&mut *transaction)
        .await?;
    sqlx::query(
        "ALTER TABLE proxiima_core.embedding_jobs
             DROP COLUMN retry_position",
    )
    .execute(&mut *transaction)
    .await?;
    sqlx::query(
        "CREATE INDEX embedding_jobs_pending_claim_idx
             ON proxiima_core.embedding_jobs
             USING btree (job_id)
             WHERE (status = 'pending'::proxiima_core.embedding_job_status)",
    )
    .execute(&mut *transaction)
    .await?;
    sqlx::query(
        "DROP TABLE proxiima_core.vector_index_unsent_intents,
                    proxiima_core.embedding_route_revisions, proxiima_core.search_continuation_plans,
                    proxiima_core.embedding_catch_ups, proxiima_core.holder_cap,
                    proxiima_core.group_account, proxiima_core.holder_count,
                    proxiima_core.holder_space_count, proxiima_core.holder_series,
                    proxiima_core.holder_blob, proxiima_core.removed_owners,
                    proxiima_core.space_cap, proxiima_core.memory_owner_move_count,
                    proxiima_core.erased_conversation, proxiima_core.erased_utterance_key,
                    proxiima_core.goal_projection",
    )
    .execute(&mut *transaction)
    .await?;
    sqlx::query(
        "WITH installed AS (
             DELETE FROM proxiima_core.owner_rls_installed
              WHERE schema_name = 'proxiima_core'
                AND table_name IN ('vector_index_unsent_intents', 'embedding_route_revisions', 'search_continuation_plans', 'embedding_catch_ups', 'holder_cap', 'group_account', 'holder_count', 'holder_space_count', 'holder_series', 'holder_blob', 'removed_owners', 'space_cap', 'memory_owner_move_count', 'erased_conversation', 'erased_utterance_key', 'goal_projection')
         )
         DELETE FROM proxiima_core.owner_rls_table
          WHERE schema_name = 'proxiima_core'
            AND table_name IN ('vector_index_unsent_intents', 'embedding_route_revisions', 'search_continuation_plans', 'embedding_catch_ups', 'holder_cap', 'group_account', 'holder_count', 'holder_space_count', 'holder_series', 'holder_blob', 'removed_owners', 'space_cap', 'memory_owner_move_count', 'erased_conversation', 'erased_utterance_key', 'goal_projection')",
    )
    .execute(&mut *transaction)
    .await?;
    undo_upload_sidecar(&mut transaction).await?;
    undo_decisions(&mut transaction).await?;
    sqlx::query("DROP INDEX proxiima_core.embedding_heads_sweep_key_idx")
        .execute(&mut *transaction)
        .await?;
    sqlx::query(
        "DROP INDEX proxiima_core.embedding_heads_owner_model_idx,
                    proxiima_core.vector_index_debt_owner_model_idx",
    )
    .execute(&mut *transaction)
    .await?;
    sqlx::query(
        "ALTER TABLE proxiima_core.vector_index_debt
             DROP COLUMN generation,
             DROP COLUMN moved_from_generation,
             DROP CONSTRAINT vector_index_debt_op_chk,
             ADD CONSTRAINT vector_index_debt_op_chk
                 CHECK ((op = ANY (ARRAY['delete'::text, 'owner'::text])))",
    )
    .execute(&mut *transaction)
    .await?;
    sqlx::query(
        "ALTER TABLE proxiima_core.embedding_heads
             DROP COLUMN vector_generation,
             DROP COLUMN passages_version",
    )
    .execute(&mut *transaction)
    .await?;
    sqlx::query("DROP SEQUENCE proxiima_core.vector_index_generation_seq")
        .execute(&mut *transaction)
        .await?;
    sqlx::query(
        "COMMENT ON TABLE proxiima_core.vector_index_debt IS \
         'What a store owes its host vector index: delete the key''s chunks, or record owner_id as their owner. Written by the embedding_heads trigger in the head change''s transaction; deleted once applied.'",
    )
    .execute(&mut *transaction)
    .await?;
    for statement in [
        // 0103, which a store with a host vector index never ran.
        "DO $$ BEGIN
             IF to_regclass('proxiima_core.embeddings_hnsw_d384') IS NOT NULL THEN
                 ALTER TABLE proxiima_core.embeddings DROP COLUMN signature;
                 DROP INDEX proxiima_core.embeddings_hnsw_d384, proxiima_core.embeddings_hnsw_d768,
                            proxiima_core.embeddings_hnsw_d1024, proxiima_core.embeddings_hnsw_d1536;
                 CREATE INDEX embeddings_hnsw_d384 ON proxiima_core.embeddings USING hnsw
                     ((vec::public.vector(384)) public.vector_cosine_ops) WHERE dim = 384;
                 CREATE INDEX embeddings_hnsw_d768 ON proxiima_core.embeddings USING hnsw
                     ((vec::public.vector(768)) public.vector_cosine_ops) WHERE dim = 768;
                 CREATE INDEX embeddings_hnsw_d1024 ON proxiima_core.embeddings USING hnsw
                     ((vec::public.vector(1024)) public.vector_cosine_ops) WHERE dim = 1024;
                 CREATE INDEX embeddings_hnsw_d1536 ON proxiima_core.embeddings USING hnsw
                     ((vec::public.vector(1536)) public.vector_cosine_ops) WHERE dim = 1536;
             END IF;
         END $$",
        "DROP INDEX proxiima_core.projection_owner_id_schema_id_memory_id_idx",
        "ALTER TABLE proxiima_core.projection
             DROP CONSTRAINT projection_pkey,
             ADD PRIMARY KEY (memory_id, schema_id)",
        // The view, triggers and policies that read the mark go with it; the
        // definitions bring them back.
        "ALTER TABLE proxiima_core.goal DROP COLUMN forgotten_at CASCADE",
        "ALTER TABLE proxiima_core.goal_head DROP COLUMN forgotten_at CASCADE",
        "DROP INDEX proxiima_core.goal_change_v1_series_idx",
        "DROP INDEX proxiima_core.goal_owner_t_handle_idx",
        "ALTER TABLE proxiima_core.goal DROP COLUMN embed_text",
        "DROP INDEX proxiima_core.memory_via_idx",
        "DROP INDEX proxiima_core.memory_forgotten_owner_t_idx",
        "DROP INDEX proxiima_core.utterance_v1_conversation_idx",
        "DROP INDEX proxiima_core.memory_owner_schema_occurred_idx",
        "DROP INDEX proxiima_core.ingest_keys_t_idx",
        "ALTER TABLE proxiima_core.goal_replay_declaration
             DROP COLUMN prior_goal_t,
             DROP COLUMN prior_handle",
        "ALTER TABLE proxiima_core.goal DROP CONSTRAINT goal_t_handle_owner_key",
        "DROP INDEX proxiima_core.goal_caller_request_key,
             proxiima_core.goal_replay_declaration_caller_key",
        "ALTER TABLE proxiima_core.goal
             DROP COLUMN edit_request,
             ADD CONSTRAINT goal_owner_id_request_id_key UNIQUE (owner_id, request_id)",
        "ALTER TABLE proxiima_core.goal
             DROP CONSTRAINT goal_evidence_cleared_empty_chk,
             DROP COLUMN evidence_cleared",
        "DROP INDEX proxiima_core.goal_prerequisite_gin",
        "ALTER TABLE proxiima_core.goal
             DROP CONSTRAINT goal_prerequisites_no_null_chk,
             DROP CONSTRAINT goal_prerequisites_not_own_chk,
             DROP COLUMN prerequisite_handles",
        "ALTER TABLE proxiima_core.goal
             DROP COLUMN change_kind,
             DROP COLUMN change_pending,
             DROP COLUMN change_reason,
             DROP COLUMN change_note,
             DROP COLUMN follows_handle",
        "ALTER TABLE proxiima_core.goal_replay_declaration
             DROP COLUMN edit_request,
             ADD CONSTRAINT goal_replay_declaration_pkey PRIMARY KEY (owner_id, request_id)",
        "ALTER TABLE proxiima_core.blob_uploads DROP COLUMN reused_here",
        "ALTER TABLE proxiima_core.blob_uploads DROP COLUMN not_carried",
        "ALTER TABLE proxiima_core.cold_purge_pending
             DROP COLUMN import_lease,
             DROP COLUMN lease_until,
             DROP COLUMN purge_claimed_until",
        "ALTER TABLE proxiima_core.agent_derivation_v1
             ADD COLUMN source_memory_ids uuid[] DEFAULT '{}'::uuid[] NOT NULL",
        "ALTER TABLE proxiima_core.goal DROP CONSTRAINT goal_terminal_close_chk",
        "CREATE TYPE proxiima_core.goal_state_prev AS ENUM
             ('Active', 'Paused', 'Achieved', 'Abandoned')",
        "ALTER TABLE proxiima_core.goal
             ALTER COLUMN state TYPE proxiima_core.goal_state_prev
             USING state::text::proxiima_core.goal_state_prev",
        "ALTER TABLE proxiima_core.goal_change_v1
             ALTER COLUMN state TYPE proxiima_core.goal_state_prev
             USING state::text::proxiima_core.goal_state_prev",
        "DROP TYPE proxiima_core.goal_state",
        "ALTER TYPE proxiima_core.goal_state_prev RENAME TO goal_state",
        "ALTER TABLE proxiima_core.goal
             ADD CONSTRAINT goal_terminal_close_chk
             CHECK (((state = ANY (ARRAY['Achieved'::proxiima_core.goal_state, 'Abandoned'::proxiima_core.goal_state])) = (close_fact_t IS NOT NULL)))",
        "ALTER TABLE proxiima_core.goal_change_v1
             DROP CONSTRAINT goal_change_v1_parent_chk,
             DROP CONSTRAINT goal_change_v1_pending_chk,
             DROP CONSTRAINT goal_change_v1_reason_chk,
             DROP COLUMN reason",
        "CREATE TYPE proxiima_core.goal_change_kind_prev AS ENUM
             ('set', 'modify', 'decompose_child', 'pause', 'resume', 'abandon', 'achieve')",
        "ALTER TABLE proxiima_core.goal_change_v1
             ALTER COLUMN change_kind TYPE proxiima_core.goal_change_kind_prev
             USING change_kind::text::proxiima_core.goal_change_kind_prev",
        "DROP TYPE proxiima_core.goal_change_kind",
        "ALTER TYPE proxiima_core.goal_change_kind_prev RENAME TO goal_change_kind",
        "ALTER TABLE proxiima_core.goal_change_v1
             ADD CONSTRAINT goal_change_v1_parent_chk
             CHECK (((change_kind = 'decompose_child'::proxiima_core.goal_change_kind) = (parent_t IS NOT NULL))),
             ADD CONSTRAINT goal_change_v1_pending_chk
             CHECK (((change_kind = 'pause'::proxiima_core.goal_change_kind) = (pending IS NOT NULL)))",
    ] {
        sqlx::query(statement).execute(&mut *transaction).await?;
    }
    sqlx::query("DELETE FROM public._sqlx_migrations WHERE version <= $1")
        .bind(crate::CORE_MIGRATION_VERSION_CEILING)
        .execute(&mut *transaction)
        .await?;
    for (version, checksum) in crate::baseline::previous_head_rows(vectors) {
        sqlx::query(
            "INSERT INTO public._sqlx_migrations
                 (version, description, success, checksum, execution_time)
             VALUES ($1, 'previous head', true, $2, 0)",
        )
        .bind(version)
        .bind(checksum)
        .execute(&mut *transaction)
        .await?;
    }
    transaction.commit().await
}

/// Put a store back to before migration 0080: the upload sidecar, its
/// memory declaration trigger, its surface row and its policy registration
/// are gone, and the memories that were stamped with it are not. The upload
/// rows it held go with the table.
///
/// # Errors
///
/// The database refusal of a statement.
pub async fn undo_upload_sidecar(connection: &mut sqlx::PgConnection) -> Result<(), sqlx::Error> {
    sqlx::query(
        "DROP TRIGGER IF EXISTS memory_declares_proxiima_core_upload_v1 ON proxiima_core.memory",
    )
    .execute(&mut *connection)
    .await?;
    sqlx::query("ALTER TABLE proxiima_core.memory DISABLE TRIGGER memory_append_only")
        .execute(&mut *connection)
        .await?;
    sqlx::query(
        "UPDATE proxiima_core.memory
            SET sidecar_tables = array_remove(sidecar_tables, 'proxiima_core.upload_v1')
          WHERE 'proxiima_core.upload_v1' = ANY (sidecar_tables)",
    )
    .execute(&mut *connection)
    .await?;
    sqlx::query("ALTER TABLE proxiima_core.memory ENABLE TRIGGER memory_append_only")
        .execute(&mut *connection)
        .await?;
    sqlx::query("DROP TABLE proxiima_core.upload_v1")
        .execute(&mut *connection)
        .await?;
    sqlx::query(
        "WITH installed AS (
             DELETE FROM proxiima_core.owner_rls_installed
              WHERE schema_name = 'proxiima_core' AND table_name = 'upload_v1'
         )
         DELETE FROM proxiima_core.owner_rls_table
          WHERE schema_name = 'proxiima_core' AND table_name = 'upload_v1'",
    )
    .execute(&mut *connection)
    .await?;
    sqlx::query("ALTER TABLE proxiima_core.spiice_surface NO FORCE ROW LEVEL SECURITY")
        .execute(&mut *connection)
        .await?;
    sqlx::query(
        "DELETE FROM proxiima_core.spiice_surface WHERE table_name = 'proxiima_core.upload_v1'",
    )
    .execute(&mut *connection)
    .await?;
    sqlx::query("ALTER TABLE ONLY proxiima_core.spiice_surface FORCE ROW LEVEL SECURITY")
        .execute(&mut *connection)
        .await?;
    Ok(())
}

/// Take 0101 and 0102 back out of a store without decisions.
async fn undo_decisions(connection: &mut sqlx::PgConnection) -> Result<(), sqlx::Error> {
    for statement in [
        "DROP TRIGGER IF EXISTS memory_declares_proxiima_core_decision_v1 ON proxiima_core.memory",
        "DROP TABLE proxiima_core.decision_sentence_original, proxiima_core.decision_sentence,
                    proxiima_core.decision_v1, proxiima_core.decision_statement",
        "DELETE FROM proxiima_core.owner_rls_installed
          WHERE schema_name = 'proxiima_core'
            AND table_name IN ('decision_v1', 'decision_statement', 'decision_sentence', 'decision_sentence_original')",
        "DELETE FROM proxiima_core.owner_rls_table
          WHERE schema_name = 'proxiima_core'
            AND table_name IN ('decision_v1', 'decision_statement', 'decision_sentence', 'decision_sentence_original')",
        "ALTER TABLE proxiima_core.spiice_surface NO FORCE ROW LEVEL SECURITY",
        "DELETE FROM proxiima_core.spiice_surface
          WHERE table_name = 'proxiima_core.decision_v1'",
        "ALTER TABLE ONLY proxiima_core.spiice_surface FORCE ROW LEVEL SECURITY",
    ] {
        sqlx::query(statement).execute(&mut *connection).await?;
    }
    Ok(())
}

/// Create `name` already migrated through the full core template of a store
/// with pgvector vectors, cloned from that template. Drop it with `drop_db`
/// like any other test database.
///
/// # Errors
///
/// Returns admin connection, template build, or clone errors.
pub async fn create_core_db(name: &str) -> Result<(), sqlx::Error> {
    let template = ensure_core_template(VectorStorage::Local).await?;
    create_named_db_from_template(name, &template).await
}

/// Clone a fresh test database from the core migrated template.
///
/// The returned [`DbGuard`] drops the clone when the test passes and keeps
/// it (printing a `psql` URL) when the test panics.
///
/// # Panics
///
/// Panics when the local test Postgres admin connection, template
/// creation, clone creation, or cloned database connection fails.
pub async fn fresh_pg(prefix: &str) -> (PgStorage, DbGuard) {
    fresh_pg_with(prefix, None).await
}

/// [`fresh_pg`] for a store whose vectors live in `index`: its database has
/// no `vector` extension.
///
/// # Panics
///
/// As [`fresh_pg`].
pub async fn fresh_pg_host_index(
    prefix: &str,
    index: Arc<dyn proxiima_core::storage_ports::VectorIndex>,
) -> (PgStorage, DbGuard) {
    fresh_pg_with(prefix, Some(index)).await
}

async fn fresh_pg_with(
    prefix: &str,
    index: Option<Arc<dyn proxiima_core::storage_ports::VectorIndex>>,
) -> (PgStorage, DbGuard) {
    let vectors = match index {
        Some(_) => VectorStorage::HostIndex,
        None => VectorStorage::Local,
    };
    let template = ensure_core_template(vectors)
        .await
        .unwrap_or_else(|e| panic!("PG required for tests but admin connect failed: {e}"));

    let db_name = create_db_from_template(prefix, &template)
        .await
        .unwrap_or_else(|e| panic!("PG required for tests but admin connect failed: {e}"));
    let (runtime_url, platform_url) = roles_for(&db_name, vectors)
        .await
        .unwrap_or_else(|e| panic!("PG required for tests but role provisioning failed: {e}"));
    let migration = proxiima_storage_pg::PgMigrationStorage::connect_with_config(
        &platform_url,
        PgPoolConfig::default(),
        PgTuning::default(),
    )
    .await
    .unwrap_or_else(|e| panic!("PG required for tests but migration connect failed: {e}"))
    .with_vector_storage(vectors);
    migration
        .run_migrations()
        .await
        .unwrap_or_else(|e| panic!("PG required for tests but migration failed: {e}"));
    migration
        .initialize_store_number(1)
        .await
        .expect("fixture store identity");
    let platform_pool = serving_platform_pool(&platform_url)
        .await
        .unwrap_or_else(|e| panic!("PG required for tests but platform connect failed: {e}"));
    let platform_scope = PgPlatformScope::new(platform_pool, &["proxiima_core"])
        .await
        .unwrap_or_else(|e| panic!("PG required for tests but platform validation failed: {e}"));
    let runtime_url = proxiima_pg_testkit::through_test_pooler(&runtime_url);
    let connected = match index {
        Some(index) => {
            PgStorage::connect_with_vector_index(
                &runtime_url,
                PgPoolConfig::default(),
                PgTuning::default(),
                platform_scope,
                1,
                index,
            )
            .await
        }
        None => {
            PgStorage::connect_with_config(
                &runtime_url,
                PgPoolConfig::default(),
                PgTuning::default(),
                platform_scope,
                1,
            )
            .await
        }
    };
    let storage = match connected {
        Ok(pg) => pg,
        Err(err) => {
            let _ = drop_db(&db_name).await;
            panic!("PG required for tests but unavailable: {err}");
        }
    };
    let admin_pool = sqlx::PgPool::connect(&db_url(&db_name))
        .await
        .unwrap_or_else(|e| panic!("PG required for tests but admin pool failed: {e}"));
    (
        storage.with_admin_pool_for_tests(admin_pool),
        DbGuard::adopt(db_name),
    )
}

/// The fixture's platform pool: direct, or through the transaction-mode
/// pooler named by `PROXIIMA_TEST_PGBOUNCER_URL` with the serving pool policy
/// (a pooler refuses the startup parameters a bare `sqlx` connect sends).
async fn serving_platform_pool(platform_url: &str) -> Result<sqlx::PgPool, StorageError> {
    if proxiima_pg_testkit::test_pooler_url().is_some() {
        return PgPoolConfig::default()
            .connect_lazy(&proxiima_pg_testkit::through_test_pooler(platform_url));
    }
    sqlx::PgPool::connect(platform_url)
        .await
        .map_err(|error| StorageError::Unavailable(error.to_string()))
}

/// `set_holder_cap` on a platform scope built from `platform_url`: the way
/// the platform's own code sets a cap.
///
/// # Errors
///
/// The refusal of the cap, or a failed connection or commit.
pub async fn set_holder_cap_for_url(
    platform_url: &str,
    holder: OwnerId,
    cap: crate::HolderCap,
) -> Result<(), StorageError> {
    let scope = PgPlatformScope::new(
        serving_platform_pool(platform_url).await?,
        &["proxiima_core"],
    )
    .await?;
    crate::set_holder_cap(&scope, holder, cap).await
}

/// `set_space_cap` on a platform scope built from `platform_url`: the way
/// the platform's own code sets a cap.
///
/// # Errors
///
/// The refusal of the cap, or a failed connection or commit.
pub async fn set_space_cap_for_url(
    platform_url: &str,
    space: OwnerId,
    memories: Option<u64>,
) -> Result<(), StorageError> {
    let scope = PgPlatformScope::new(
        serving_platform_pool(platform_url).await?,
        &["proxiima_core"],
    )
    .await?;
    crate::set_space_cap(&scope, space, memories).await
}

/// `holder_holdings` on a platform scope built from `platform_url`.
///
/// # Errors
///
/// The refusal of the read, or a failed connection.
pub async fn holder_holdings_for_url(
    platform_url: &str,
    holders: &[OwnerId],
) -> Result<Vec<(OwnerId, crate::HolderHoldings)>, StorageError> {
    let scope = PgPlatformScope::new(
        serving_platform_pool(platform_url).await?,
        &["proxiima_core"],
    )
    .await?;
    crate::holder_holdings(&scope, holders).await
}

/// Clone a typed Abstraction admission with a citation present at INSERT.
///
/// This fixture exists because production Abstraction authoring currently
/// does not expose citation input, while the append-only memory trigger
/// intentionally rejects retrofitting `blob_id` onto an existing admission.
/// The clone preserves the template's owner, content, pins, and sidecar
/// payload, but receives fresh canonical identities and the supplied blob.
///
/// # Errors
///
/// Returns database errors when the template, citation, or cloned sidecar
/// cannot be admitted atomically.
#[cfg(feature = "testkit")]
pub async fn cited_abstraction_from_template(
    pool: &sqlx::PgPool,
    template: MemoryId,
    blob_id: Uuid,
) -> Result<MemoryId, sqlx::Error> {
    let handle = new_memory_uuid(memory_store_number(template.into_inner()));
    let memory = new_memory_uuid(memory_store_number(template.into_inner()));
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO proxiima_core.memory_head
             (handle, kind, schema_id, owner_id, t, publication_sequence)
         SELECT $1, kind, schema_id, owner_id, $2, 0
           FROM proxiima_core.memory_head
          WHERE handle = (SELECT handle FROM proxiima_core.memory_including_forgotten WHERE t = $3)",
    )
    .bind(handle)
    .bind(memory)
    .bind(template.into_inner())
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO proxiima_core.memory
             (handle, t, kind, owner_id, schema_id, source_id, ingest_key,
              blob_id, content_id, origins, refs, sidecar_tables, goal_refs,
              guided_by, reads, occurred_at, by, via, lexical_language, forgotten_at)
         SELECT $1, $2, kind, owner_id, schema_id, NULL, NULL,
                $3, content_id, origins, refs, sidecar_tables, goal_refs,
                guided_by, reads, occurred_at, by, via, lexical_language, forgotten_at
           FROM proxiima_core.memory_including_forgotten
          WHERE t = $4",
    )
    .bind(handle)
    .bind(memory)
    .bind(blob_id)
    .bind(template.into_inner())
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO proxiima_core.agent_derivation_v1
             (t, title, body, tags, idempotency_key,
              model_id, client_name, client_version)
         SELECT $1, title, body, tags, NULL,
                model_id, client_name, client_version
           FROM proxiima_core.agent_derivation_v1
          WHERE t = $2",
    )
    .bind(memory)
    .bind(template.into_inner())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(MemoryId::new(memory))
}

/// Connect a disposable database through the real split-role boot sequence.
///
/// Test callers pass the administrator URL used to create the database. The
/// database name is taken from its final path component; role provisioning,
/// migrations, platform validation, and runtime connection then happen in
/// the same order as production boot.
///
/// # Errors
///
/// Refuses an invalid database URL or failed role provisioning, migration,
/// platform validation, or database connection.
#[cfg(feature = "testkit")]
pub async fn connect_for_tests(url: String) -> Result<PgStorage, StorageError> {
    let database = url
        .rsplit('/')
        .next()
        .and_then(|path| path.split('?').next())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| {
            StorageError::Unavailable("test database URL has no database name".into())
        })?;
    let (runtime_url, platform_url) = split_role_urls(database)
        .await
        .map_err(|error| StorageError::Unavailable(error.to_string()))?;
    let migration = proxiima_storage_pg::PgMigrationStorage::connect_with_config(
        &platform_url,
        PgPoolConfig::default(),
        PgTuning::default(),
    )
    .await?;
    migration.run_migrations().await?;
    migration.initialize_store_number(1).await?;
    let platform_pool = serving_platform_pool(&platform_url).await?;
    let platform_scope = PgPlatformScope::new(platform_pool, &["proxiima_core"]).await?;
    let storage = PgStorage::connect_with_config(
        &proxiima_pg_testkit::through_test_pooler(&runtime_url),
        PgPoolConfig::default(),
        PgTuning::default(),
        platform_scope,
        1,
    )
    .await?;
    let admin_pool = sqlx::PgPool::connect(&url)
        .await
        .map_err(|error| StorageError::Unavailable(error.to_string()))?;
    Ok(storage.with_admin_pool_for_tests(admin_pool))
}

impl PgStorage {
    /// Test-only serving connection using the real split-role boot sequence.
    ///
    /// # Errors
    ///
    /// Returns the provisioning, migration, validation, or connection error
    /// from [`connect_for_tests`].
    #[cfg(feature = "testkit")]
    pub async fn connect_for_tests(url: String) -> Result<Self, StorageError> {
        connect_for_tests(url).await
    }
}

/// Register `user` in `proxiima_core.owners` the way the first write under it
/// does ([`crate::access::owner_registry::ensure_owner_row`]). Idempotent.
///
/// # Errors
///
/// Storage errors from the registration.
pub async fn create_user(pool: &sqlx::PgPool, user: UserId) -> Result<(), StorageError> {
    let mut conn = pool
        .acquire()
        .await
        .map_err(|err| StorageError::Unavailable(err.to_string()))?;
    crate::access::owner_registry::ensure_owner_row(&mut conn, &OwnerId::from(user)).await?;
    Ok(())
}

/// Register `group` as a group in `proxiima_core.owners`, the way a host
/// creates one before writing under it
/// ([`crate::access::owner_registry::register_group`]). Idempotent; an id
/// already registered as a user is a `Conflict`.
///
/// # Errors
///
/// Storage errors from the registration.
pub async fn create_group(pool: &sqlx::PgPool, group: GroupId) -> Result<(), StorageError> {
    let mut conn = pool
        .acquire()
        .await
        .map_err(|err| StorageError::Unavailable(err.to_string()))?;
    crate::access::owner_registry::register_group(&mut conn, group).await
}

/// Grant `member` the `relation` in `group` the way the engine's
/// `add_member` does
/// ([`crate::access::owner_columns::add_group_member_on_connection`]): an
/// unseen group is registered first, a user member adds a person relation,
/// and a group member attaches that group as a child. Idempotent.
///
/// # Errors
///
/// `Conflict` when `group` is registered as a user or the child group is
/// already attached elsewhere; other storage errors from the write.
pub async fn add_member(
    pool: &sqlx::PgPool,
    group: GroupId,
    member: impl Into<OwnerId>,
    relation: Relation,
) -> Result<(), StorageError> {
    let mut conn = pool
        .acquire()
        .await
        .map_err(|err| StorageError::Unavailable(err.to_string()))?;
    crate::access::owner_columns::add_group_member_on_connection(
        &mut conn,
        group,
        member.into(),
        relation,
    )
    .await?;
    Ok(())
}

/// Insert the Goal access grant of `subject` on `goal` with `role`, at the
/// Goal's current controller generation. Raw INSERT: the grant port takes a
/// permit only the engine mints. No row is written when `goal` has no head.
///
/// # Errors
///
/// The database refusal of the insert.
pub async fn insert_goal_grant<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    goal: Uuid,
    subject: Uuid,
    granted_by: Uuid,
    role: Role,
) -> Result<(), sqlx::Error> {
    let columns = crate::access::role_columns::RoleColumns::of(role);
    sqlx::query(
        "INSERT INTO proxiima_core.goal_access_grant
             (goal_handle, subject_id, read_ceiling, write_ceiling, goal_access, administers,
              manage, controller_generation, granted_by)
         SELECT $1, $2, $4, $5, $6, $7, $8, authority_generation, $3
           FROM proxiima_core.goal_head
          WHERE handle = $1",
    )
    .bind(goal)
    .bind(subject)
    .bind(granted_by)
    .bind(columns.read_ceiling)
    .bind(columns.write_ceiling)
    .bind(columns.goal_access)
    .bind(columns.administers)
    .bind(columns.manage)
    .execute(executor)
    .await?;
    Ok(())
}

/// Insert a live delegated grant for `core_remember` that reads and writes
/// Facts only, written by `by` through `via`. Raw INSERT: the delegation port
/// takes a permit only the engine mints.
///
/// # Errors
///
/// The database refusal of the insert.
pub async fn insert_delegated_grant<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    delegation_id: Uuid,
    subject: Uuid,
    owner: Uuid,
    by: Uuid,
    via: Option<Uuid>,
) -> Result<(), sqlx::Error> {
    let columns = crate::access::role_columns::RoleColumns::of(Role::ingest());
    sqlx::query(
        "INSERT INTO proxiima_core.delegated_authority_grants
             (delegation_id, subject_user_id, owner_id, tool_name,
              read_ceiling, write_ceiling, goal_access, administers,
              expires_at, issued_at, \"by\", via)
         VALUES ($1, $2, $3, 'core_remember', $4, $5, $6, $7,
                 TIMESTAMPTZ '2030-01-01 00:00:00Z',
                 TIMESTAMPTZ '2026-01-01 00:00:00Z', $8, $9)",
    )
    .bind(delegation_id)
    .bind(subject)
    .bind(owner)
    .bind(columns.read_ceiling)
    .bind(columns.write_ceiling)
    .bind(columns.goal_access)
    .bind(columns.administers)
    .bind(by)
    .bind(via)
    .execute(executor)
    .await?;
    Ok(())
}

/// A memory with defaults, written through the port the product uses
/// ([`FactIngestPort::ingest_fact_atomic`]): name only the fields a test
/// asserts on.
#[derive(Debug, Clone)]
pub struct TestMemory {
    command: FactWriteCommand,
}

impl TestMemory {
    /// A payload-less `core/test-fact-v1` Fact with no source, receipt,
    /// references or citation.
    #[must_use]
    pub fn fact() -> Self {
        Self::from_command(FactWriteCommand {
            schema_id: SchemaId::new("core/test-fact-v1".to_owned()),
            schema_version: SchemaVersion::new(1),
            handle: None,
            source_id: None,
            ingest_key: None,
            payload: Vec::new(),
            rendered_text: None,
            lexical_language: None,
            receipt: None,
            occurred_at: None,
            citation: None,
            additional_references: Vec::new(),
            refs: Vec::new(),
            blob_id: None,
            kind: MemoryKind::Fact,
            request: None,
        })
    }

    /// Write a command the test built itself, such as a typed spiice payload.
    #[must_use]
    pub fn from_command(command: FactWriteCommand) -> Self {
        Self { command }
    }

    /// The memory kind (Fact, Abstraction or Perspective).
    #[must_use]
    pub fn kind(mut self, kind: MemoryKind) -> Self {
        self.command.kind = kind;
        self
    }

    /// Append a version to this series instead of starting a new one.
    #[must_use]
    pub fn handle(mut self, handle: Uuid) -> Self {
        self.command.handle = Some(handle);
        self
    }

    /// Cite the blob `blob_id`, a row the test wrote itself.
    #[must_use]
    pub fn blob(mut self, blob_id: Uuid) -> Self {
        self.command.blob_id = Some(blob_id);
        self
    }

    /// Admit the memory from `source_id` under `ingest_key`.
    #[must_use]
    pub fn source(mut self, source_id: &str, ingest_key: &str) -> Self {
        self.command.source_id = Some(source_id.to_owned());
        self.command.ingest_key = Some(ingest_key.to_owned());
        self
    }

    /// The memories this one references.
    #[must_use]
    pub fn references(mut self, references: Vec<EdgeEndpoint>) -> Self {
        self.command.additional_references = references;
        self
    }

    /// Observation-neutral pins (visit, write-act).
    #[must_use]
    pub fn refs(mut self, refs: Vec<Uuid>) -> Self {
        self.command.refs = refs;
        self
    }

    /// Write the memory under `owner`.
    ///
    /// # Errors
    ///
    /// The storage error the write refuses with.
    pub async fn create(
        self,
        pg: &PgStorage,
        owner: OwnerId,
    ) -> Result<FactIngestOutcome, StorageError> {
        let permit = OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact);
        pg.ingest_fact_atomic(&permit, &self.command, None).await
    }

    /// Write the memory under `owner` in `session`, which holds the write's
    /// locks until it commits.
    ///
    /// # Errors
    ///
    /// The storage error the write refuses with.
    pub async fn create_in(
        self,
        session: &mut dyn proxiima_core::storage_ports::WriteSession,
        owner: OwnerId,
    ) -> Result<FactIngestOutcome, StorageError> {
        let authorized = proxiima_core::verbs::fact_ingest::AuthorizedFactWrite::new_for_tests(
            OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact),
            self.command,
            None,
            Vec::new(),
        );
        session
            .ingest_authorized_fact(&authorized, &proxiima_core::WriteSpaces::declined())
            .await
    }
}

#[cfg(test)]
pub(crate) async fn create_interpretation(
    pg: &PgStorage,
    owner: OwnerId,
    payload: proxiima_core::InterpretationV1,
) -> Result<MemoryId, StorageError> {
    use proxiima_core::PerspectivePayload as _;
    use proxiima_core::verbs::fact_ingest::{AuthorizedFactWrite, AuthorizedNodeLinks};
    let mut command = TestMemory::fact().kind(MemoryKind::Perspective).command;
    command.schema_id = proxiima_core::InterpretationV1::schema_id();
    command.schema_version = SchemaVersion::new(proxiima_core::InterpretationV1::SCHEMA_VERSION);
    command.lexical_language =
        Some(proxiima_core::lexical_language::LEXICAL_LANGUAGE_DEPLOYMENT_DEFAULT.to_owned());
    let references = payload
        .references()
        .into_iter()
        .map(|reference| reference.target)
        .collect();
    let authorized = AuthorizedFactWrite::new_with_links_for_tests(
        OwnerWritePermit::new_for_tests(owner, MemoryKind::Perspective),
        command,
        None,
        Vec::new(),
        AuthorizedNodeLinks::new_for_tests(Vec::new(), references),
    )
    .with_sidecar_payloads_for_tests(vec![proxiima_core::SidecarPayload::perspective(payload)]);
    Ok(pg
        .ingest_authorized_fact(&authorized, &proxiima_core::WriteSpaces::declined())
        .await?
        .memory_id)
}

/// Stable writer for synthetic storage rows with no authenticated request.
#[must_use]
pub const fn writer() -> proxiima_core::WriterAttribution {
    proxiima_core::WriterAttribution {
        by: uuid::Uuid::from_u128(0x509),
        via: None,
    }
}

/// One Fact admitted through the production admission phases
/// (`ingest_fact_timeseries`), with its payload written by
/// `PgSidecarWriter::insert_memory_sidecar`, which is where the generated
/// projection statement runs. For a suite outside the crate that must not
/// hand-INSERT the sidecar row, and whose pinned baseline fixes the rows
/// this path writes: the write port stamps a writer and a content row of its
/// own per payload. Returns the new version's id and its series handle.
///
/// # Errors
///
/// Storage errors from the admission or the sidecar write.
pub async fn admit_fact_with_sidecar(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    owner: OwnerId,
    command: &FactWriteCommand,
    payload: &proxiima_core::SidecarPayload,
    sidecar_tables: &[String],
) -> Result<(MemoryId, Uuid), StorageError> {
    let outcome = crate::verbs::memory_timeseries::ingest_fact_timeseries(
        tx,
        crate::verbs::memory_timeseries::MemoryAdmissionDraft {
            store_number: 1,
            natural_key: None,
            owner: &owner,
            writer: writer(),
            draft: command,
            origins: &[],
            references: &[],
            sidecar_tables,
            scopes: &[],
            payloads: &[],
            reads: &proxiima_core::BoundReadSet::default(),
        },
        None,
    )
    .await?;
    crate::core_pg_sidecars()
        .writing(command)
        .insert_memory_sidecar(tx, outcome.memory_id, payload)
        .await?;
    Ok((outcome.memory_id, outcome.handle))
}

/// A Content row for `(owner, schema_id, content_hash)`, written the way an
/// admission writes it (`crate::verbs::content::ensure_content`); an
/// existing row for the same triple is reused. Returns its `content_id`.
///
/// # Errors
///
/// Storage errors from the write.
pub async fn create_content(
    pool: &sqlx::PgPool,
    owner: OwnerId,
    schema_id: &str,
    content_hash: [u8; 32],
) -> Result<Uuid, StorageError> {
    let mut tx = pool
        .begin()
        .await
        .map_err(|err| StorageError::Unavailable(err.to_string()))?;
    let content_id = crate::verbs::content::ensure_content(
        &mut tx,
        owner.into_inner(),
        schema_id,
        &content_hash,
    )
    .await?;
    tx.commit()
        .await
        .map_err(|err| StorageError::Unavailable(err.to_string()))?;
    Ok(content_id)
}

/// Point memory rows at a content row of the corpus's choosing. The
/// append-only trigger refuses that update, so this switches the trigger
/// off for the one statement. For a corpus that declares its own content
/// graph; a test of the write path writes payloads instead.
///
/// `rows` is the `WHERE` clause over `proxiima_core.memory`; `$1` is `ids`.
///
/// # Errors
///
/// Storage errors from the update.
pub async fn repoint_content(
    pool: &sqlx::PgPool,
    rows: &'static str,
    ids: &[Uuid],
    content_id: Option<Uuid>,
) -> Result<(), StorageError> {
    let unavailable = |err: sqlx::Error| StorageError::Unavailable(err.to_string());
    let mut update =
        proxiima_core::SqlText::new("UPDATE proxiima_core.memory SET content_id = $2 WHERE ");
    update.push(rows);
    let mut tx = pool.begin().await.map_err(unavailable)?;
    sqlx::query("ALTER TABLE proxiima_core.memory DISABLE TRIGGER memory_append_only")
        .execute(&mut *tx)
        .await
        .map_err(unavailable)?;
    sqlx::query(update)
        .bind(ids)
        .bind(content_id)
        .execute(&mut *tx)
        .await
        .map_err(unavailable)?;
    sqlx::query("ALTER TABLE proxiima_core.memory ENABLE TRIGGER memory_append_only")
        .execute(&mut *tx)
        .await
        .map_err(unavailable)?;
    tx.commit().await.map_err(unavailable)
}

fn unit_vector(width: usize) -> Vec<f32> {
    let mut values = vec![0.0; width];
    values[0] = 1.0;
    values
}

/// An entity an embedding is written for: a Fact by its [`MemoryId`], a
/// Goal by its [`GoalId`](proxiima_core::GoalId), or any
/// [`EmbeddableEntityRef`](proxiima_core::EmbeddableEntityRef) (an
/// Abstraction or a Perspective).
pub trait EmbeddingTarget {
    /// The embeddable entity this names.
    fn entity(self) -> proxiima_core::EmbeddableEntityRef;
}

impl EmbeddingTarget for MemoryId {
    fn entity(self) -> proxiima_core::EmbeddableEntityRef {
        proxiima_core::EmbeddableEntityRef::Memory {
            kind: proxiima_core::MemoryKind::Fact,
            memory_id: self,
        }
    }
}

impl EmbeddingTarget for proxiima_core::GoalId {
    fn entity(self) -> proxiima_core::EmbeddableEntityRef {
        proxiima_core::EmbeddableEntityRef::Goal(self)
    }
}

impl EmbeddingTarget for proxiima_core::EmbeddableEntityRef {
    fn entity(self) -> proxiima_core::EmbeddableEntityRef {
        self
    }
}

/// Where a test writes an embedding: a [`PgStorage`], or the admin pool of a
/// database a host under test serves, when the test holds no storage handle.
/// The pool write is the local vector write in a plain transaction, so it is
/// only right for a role that bypasses row security and a store whose vectors
/// live in the database; any other role is refused.
#[async_trait::async_trait]
pub trait EmbeddingHome: Sync {
    /// Write one new embedding version of `entity` the way the embedding port
    /// does once it has checked the job claim; returns the version written.
    ///
    /// # Errors
    ///
    /// Storage errors from the write.
    async fn write_embedding(
        &self,
        owner: &OwnerId,
        entity: proxiima_core::EmbeddableEntityRef,
        vectors: &[proxiima_core::SpaceVector],
    ) -> Result<i32, StorageError>;
}

#[async_trait::async_trait]
impl EmbeddingHome for PgStorage {
    async fn write_embedding(
        &self,
        owner: &OwnerId,
        entity: proxiima_core::EmbeddableEntityRef,
        vectors: &[proxiima_core::SpaceVector],
    ) -> Result<i32, StorageError> {
        use proxiima_core::storage_ports::{
            EmbeddingWrite, EmbeddingWritePort, EmbeddingWriteProof,
        };
        let outcomes = self
            .insert_embeddings(&[EmbeddingWrite {
                owner,
                entity,
                vectors,
                route_revision: None,
                proof: EmbeddingWriteProof::for_direct_write_for_tests(),
            }])
            .await?;
        Ok(outcomes
            .into_iter()
            .next()
            .map_or(0, |outcome| outcome.embedding_version))
    }
}

#[async_trait::async_trait]
impl<T: EmbeddingHome + Send> EmbeddingHome for Arc<T> {
    async fn write_embedding(
        &self,
        owner: &OwnerId,
        entity: proxiima_core::EmbeddableEntityRef,
        vectors: &[proxiima_core::SpaceVector],
    ) -> Result<i32, StorageError> {
        self.as_ref().write_embedding(owner, entity, vectors).await
    }
}

#[async_trait::async_trait]
impl EmbeddingHome for sqlx::PgPool {
    async fn write_embedding(
        &self,
        owner: &OwnerId,
        entity: proxiima_core::EmbeddableEntityRef,
        vectors: &[proxiima_core::SpaceVector],
    ) -> Result<i32, StorageError> {
        let mut tx = self
            .begin()
            .await
            .map_err(|err| StorageError::Unavailable(err.to_string()))?;
        // Under row security the write would see no entity and report "nothing
        // written", which a test would take for a seeded row.
        let sees_every_row: bool = sqlx::query_scalar(
            "SELECT rolsuper OR rolbypassrls FROM pg_catalog.pg_roles WHERE rolname = current_user",
        )
        .fetch_one(tx.as_mut())
        .await
        .map_err(crate::error::map_err)?;
        if !sees_every_row {
            return Err(StorageError::Internal(
                "an embedding is seeded through a pool only as a role that bypasses row security"
                    .into(),
            ));
        }
        let written = crate::verbs::fact_embeddings::insert_embeddings(
            &mut tx,
            &[crate::verbs::fact_embeddings::EmbeddingHeadWrite {
                owner,
                entity,
                vectors,
            }],
        )
        .await?;
        tx.commit()
            .await
            .map_err(|err| StorageError::Unavailable(err.to_string()))?;
        Ok(written[0].embedding_version)
    }
}

/// Write one new embedding version of `target` (a Fact, a Goal or a derived
/// memory) in the 1024-wide space of `model_id`, `chunks` unit vectors long,
/// through the write the embedding port makes
/// (`PgStorage::insert_embedding_version`): the head advances to the new
/// version, and an ineligible entity (forgotten, or not `owner`'s) writes
/// nothing. Returns the version written, `0` when nothing was.
///
/// # Errors
///
/// Storage errors from the write.
pub async fn create_embedding(
    home: &impl EmbeddingHome,
    owner: OwnerId,
    target: impl EmbeddingTarget,
    model_id: &str,
    chunks: usize,
) -> Result<i32, StorageError> {
    let width = proxiima_core::EmbeddingDim::D1024.width();
    create_embedding_of(
        home,
        owner,
        target,
        model_id,
        vec![unit_vector(width); chunks],
    )
    .await
}

/// [`create_embedding`] with the chunk vectors named by the test. Every
/// vector has the same width, one the product supports
/// ([`EmbeddingDim`](proxiima_core::EmbeddingDim)). The write is the one the
/// embedding write port makes once it has checked the job claim.
///
/// # Errors
///
/// `Internal` when no vector is given or the width is not a supported
/// dimension; otherwise the storage errors from the write.
pub async fn create_embedding_of(
    home: &impl EmbeddingHome,
    owner: OwnerId,
    target: impl EmbeddingTarget,
    model_id: &str,
    chunks: Vec<Vec<f32>>,
) -> Result<i32, StorageError> {
    let width = chunks.first().map_or(0, Vec::len);
    let dim = proxiima_core::EmbeddingDim::from_width(width).ok_or_else(|| {
        StorageError::Internal(format!("{width} is not a supported embedding width"))
    })?;
    let space = proxiima_core::EmbeddingSpace::new(model_id, dim);
    let vectors = chunks
        .into_iter()
        .map(|values| {
            proxiima_core::SpaceVector::new(space.clone(), values)
                .map_err(|err| StorageError::Internal(err.to_string()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    home.write_embedding(&owner, target.entity(), &vectors)
        .await
}

/// Queue `entity_id` for embedding in the 1024-wide space of `model_id`, the
/// way a write that makes it embeddable does
/// (`crate::verbs::fact_embeddings::enqueue_embedding_jobs_in_tx`).
///
/// # Errors
///
/// Storage errors from the write.
pub async fn enqueue_embedding_job(
    pg: &PgStorage,
    owner: OwnerId,
    entity_id: Uuid,
    model_id: &str,
) -> Result<(), StorageError> {
    let space = proxiima_core::EmbeddingSpace::new(model_id, proxiima_core::EmbeddingDim::D1024);
    let mut tx = pg.platform_transaction().await?;
    crate::verbs::fact_embeddings::enqueue_embedding_jobs_in_tx(
        &mut tx,
        owner.into_inner(),
        &[entity_id],
        [&space],
    )
    .await?;
    tx.commit()
        .await
        .map_err(|err| StorageError::Unavailable(err.to_string()))
}

/// One batch of a purge of `owner`'s embedding state outside `keep` through
/// a route read at `revision`, up to `limit` rows per table: the batch the
/// engine's purge repeats until one deletes fewer than its limit
/// (`crate::verbs::fact_embeddings::purge_embedding_spaces`).
///
/// # Errors
///
/// As the batch: `RouteRevisionStale` below the Owner's minimum, otherwise
/// storage errors from the deletes.
pub async fn purge_embedding_batch(
    pg: &PgStorage,
    owner: OwnerId,
    keep: &[proxiima_core::EmbeddingSpace],
    limit: i64,
    revision: Option<u64>,
) -> Result<proxiima_core::EmbeddingPurgeOutcome, StorageError> {
    crate::verbs::fact_embeddings::purge_embedding_spaces(
        pg.pool_for_tests(),
        &pg.platform_scope_for_host(),
        &owner,
        keep,
        limit,
        revision,
    )
    .await
}

/// Wait until `count` backends of `pool`'s database wait on a lock of any
/// kind: an advisory lock, a row, a transaction.
///
/// # Panics
///
/// When fewer wait after five seconds, or the read fails.
pub async fn wait_for_lock_waiters(pool: &sqlx::PgPool, count: i64) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(DISTINCT l.pid)
               FROM pg_locks l
               JOIN pg_stat_activity a ON a.pid = l.pid
              WHERE NOT l.granted
                AND a.datname = current_database()",
        )
        .fetch_one(pool)
        .await
        .expect("read lock waiters");
        if waiting >= count {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected {count} lock waiters, saw {waiting}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// Wait until a backend waits on `owner`'s embedding route revision lock
/// (`crate::verbs::fact_embeddings::hold_route_revision_tx`).
///
/// # Panics
///
/// When none waits after five seconds, or the read fails.
pub async fn wait_for_route_lock_waiter(pool: &sqlx::PgPool, owner: OwnerId) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let waiting: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1
                   FROM pg_locks l,
                        LATERAL (SELECT hashtextextended(
                            'proxiima-embedding-route-rev:' || $1::text, 0) AS h) k
                  WHERE l.locktype = 'advisory'
                    AND l.objsubid = 1
                    AND NOT l.granted
                    AND l.database = (SELECT oid FROM pg_database
                                       WHERE datname = current_database())
                    AND l.classid::bigint = ((k.h >> 32) & x'ffffffff'::bigint)
                    AND l.objid::bigint = (k.h & x'ffffffff'::bigint)
             )",
        )
        .bind(owner.into_inner())
        .fetch_one(pool)
        .await
        .expect("read route lock waiters");
        if waiting {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected a waiter on owner {owner}'s route revision lock"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// A `core/agent-note-v1` Fact with defaults, written the way production
/// writes a typed Fact: the payload through the ordinary ingest, so the
/// admission stamps `sidecar_tables` and fills the sidecar and projection
/// rows. Name only what a test asserts on.
#[derive(Debug, Clone)]
pub struct TestNote {
    note: proxiima_core::AgentNoteV1,
    language: String,
    handle: Option<Uuid>,
    blob_id: Option<Uuid>,
    occurred_at: Option<time::OffsetDateTime>,
    writer: Option<UserId>,
}

impl TestNote {
    /// A note with no tags.
    #[must_use]
    pub fn new(title: &str, body: &str) -> Self {
        Self {
            note: proxiima_core::AgentNoteV1 {
                note_id: Uuid::now_v7(),
                title: title.to_owned(),
                body: body.to_owned(),
                tags: Vec::new(),
                idempotency_key: None,
            },
            language: proxiima_core::lexical_language::LEXICAL_LANGUAGE_DEPLOYMENT_DEFAULT
                .to_owned(),
            handle: None,
            blob_id: None,
            occurred_at: None,
            writer: None,
        }
    }

    /// Write the note as `writer`, where a test asserts who wrote it.
    #[must_use]
    pub fn written_by(mut self, writer: UserId) -> Self {
        self.writer = Some(writer);
        self
    }

    /// Append a version to this series instead of starting a new one.
    #[must_use]
    pub fn handle(mut self, handle: Uuid) -> Self {
        self.handle = Some(handle);
        self
    }

    /// Cite the blob `blob_id`, a row the test wrote itself.
    #[must_use]
    pub fn blob(mut self, blob_id: Uuid) -> Self {
        self.blob_id = Some(blob_id);
        self
    }

    /// Record a backdated observation.
    #[must_use]
    pub fn occurred_at(mut self, at: time::OffsetDateTime) -> Self {
        self.occurred_at = Some(at);
        self
    }

    /// The note's tags.
    #[must_use]
    pub fn tags(mut self, tags: &[&str]) -> Self {
        self.note.tags = tags.iter().map(|tag| (*tag).to_owned()).collect();
        self
    }

    /// The lexical language the write names for its search row.
    #[must_use]
    pub fn language(mut self, language: &str) -> Self {
        language.clone_into(&mut self.language);
        self
    }

    /// Write the note under `owner`.
    ///
    /// # Errors
    ///
    /// The storage error the write refuses with.
    pub async fn create(
        self,
        pg: &PgStorage,
        owner: OwnerId,
    ) -> Result<FactIngestOutcome, StorageError> {
        use proxiima_core::FactPayload as _;
        let mut command = FactWriteCommand::from_payload("test-note", &self.note);
        // `agent-note-v1` is a per-row language policy: the write names one.
        command.lexical_language = Some(self.language);
        if let Some(at) = self.occurred_at {
            command = command.occurred_at(at);
        }
        command.handle = self.handle;
        command.blob_id = self.blob_id;
        let permit = match self.writer {
            Some(writer) => OwnerWritePermit::written_by_for_tests(owner, MemoryKind::Fact, writer),
            None => OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact),
        };
        let authorized = proxiima_core::verbs::fact_ingest::AuthorizedFactWrite::new_for_tests(
            permit,
            command,
            proxiima_core::AgentNoteV1::sidecar_table().map(str::to_owned),
            Vec::new(),
        )
        .with_sidecar_payloads_for_tests(vec![proxiima_core::SidecarPayload::fact(self.note)]);
        pg.ingest_authorized_fact(&authorized, &proxiima_core::WriteSpaces::declined())
            .await
    }
}

/// A `core/upload-v1` Fact written the way the upload lane writes it: the
/// payload through the ordinary ingest, with the language the lane names.
#[derive(Debug, Clone)]
pub struct TestUpload {
    upload: proxiima_core::UploadV1,
}

impl TestUpload {
    /// An upload of `filename`.
    #[must_use]
    pub fn new(filename: &str) -> Self {
        Self {
            upload: proxiima_core::UploadV1 {
                filename: filename.to_owned(),
                mime: "application/octet-stream".to_owned(),
                byte_len: 3,
                content_hash: Uuid::now_v7().simple().to_string(),
            },
        }
    }

    /// Write the upload under `owner`.
    ///
    /// # Errors
    ///
    /// The storage error the write refuses with.
    pub async fn create(
        self,
        pg: &PgStorage,
        owner: OwnerId,
    ) -> Result<FactIngestOutcome, StorageError> {
        use proxiima_core::FactPayload as _;
        let command = FactWriteCommand::from_payload("test-upload", &self.upload)
            .with_lexical_language(Some(proxiima_core::UploadV1::LEXICAL_LANGUAGE.to_owned()));
        let authorized = proxiima_core::verbs::fact_ingest::AuthorizedFactWrite::new_for_tests(
            OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact),
            command,
            proxiima_core::UploadV1::sidecar_table().map(str::to_owned),
            Vec::new(),
        )
        .with_sidecar_payloads_for_tests(vec![proxiima_core::SidecarPayload::fact(self.upload)]);
        pg.ingest_authorized_fact(&authorized, &proxiima_core::WriteSpaces::declined())
            .await
    }
}

impl TestMemory {
    /// Cite an object of `schema_id` with `content_hash`: the admission
    /// creates the blob, and [`FactIngestOutcome::cited_object_id`] names it.
    #[must_use]
    pub fn cites(mut self, schema_id: &str, content_hash: [u8; 32]) -> Self {
        self.command.citation = Some(
            proxiima_core::verbs::fact_ingest::CitationSpec::v1(schema_id, content_hash).into(),
        );
        self
    }
}

/// An Active `core/task-v1` Goal with defaults, written through the
/// Goal writer ([`crate::verbs::goal_timeseries::write_goal`]): the head and
/// the first version land together.
#[derive(Debug, Clone)]
pub struct TestGoal {
    command: crate::verbs::goal_timeseries::GoalWriteCommand,
}

impl TestGoal {
    /// A goal named by its idempotency `request_id`, with no write-act.
    #[must_use]
    pub fn new(request_id: &str) -> Self {
        Self {
            command: crate::verbs::goal_timeseries::GoalWriteCommand {
                prerequisite_handles: Vec::new(),
                handle: None,
                schema_id: "core/task-v1".to_owned(),
                title: "test goal".to_owned(),
                text: None,
                state: proxiima_core::verbs::goal_write::GoalState::Active,
                request_id: goal_request_key(request_id),
                close_fact_t: None,
                motivated_by: Vec::new(),
                dependency_t: Vec::new(),
                evidence_t: Vec::new(),
                evidence_cleared: false,
                mint_write_act: false,
                write_act_t: None,
                parent_handle: None,
            },
        }
    }

    /// The goal's title.
    #[must_use]
    pub fn title(mut self, title: &str) -> Self {
        title.clone_into(&mut self.command.title);
        self
    }

    /// The schema of its payload, which no host needs to link.
    #[must_use]
    pub fn schema(mut self, schema_id: &str) -> Self {
        schema_id.clone_into(&mut self.command.schema_id);
        self
    }

    /// The next version of the series `handle`.
    #[must_use]
    pub fn version_of(mut self, handle: Uuid) -> Self {
        self.command.handle = Some(handle);
        self
    }

    /// A Perspective of the goal's owner that motivates it.
    #[must_use]
    pub fn motivated_by(mut self, perspective: MemoryId) -> Self {
        self.command.motivated_by.push(perspective.into_inner());
        self
    }

    /// Write the goal under `owner`.
    ///
    /// # Errors
    ///
    /// The storage error the write refuses with.
    pub async fn create(
        self,
        pg: &PgStorage,
        owner: OwnerId,
    ) -> Result<crate::verbs::goal_timeseries::GoalWriteOutcome, StorageError> {
        let mut tx = pg.platform_transaction().await?;
        let outcome =
            crate::verbs::goal_timeseries::write_goal(&mut tx, &owner, writer(), &self.command, 1)
                .await?;
        tx.commit()
            .await
            .map_err(|err| StorageError::Unavailable(err.to_string()))?;
        Ok(outcome)
    }
}

/// A `core/agent-derivation-v1` Abstraction or Perspective with defaults,
/// written the way production writes a typed derived memory: the payload
/// through the typed ingest, so the admission stamps `sidecar_tables`, fills
/// the sidecar and projection rows, and records the origin edge. Name only
/// what a test asserts on.
#[derive(Debug, Clone)]
pub struct TestDerived {
    kind: MemoryKind,
    origin: EdgeEndpoint,
    derivation: proxiima_core::AgentDerivationV1,
}

impl TestDerived {
    /// An Abstraction grounded in the Fact `origin`.
    #[must_use]
    pub fn abstraction(origin: MemoryId) -> Self {
        Self::new(
            MemoryKind::Abstraction,
            EdgeEndpoint::memory(proxiima_core::MemoryKind::Fact, origin),
        )
    }

    /// A Perspective over the Abstraction `origin`.
    #[must_use]
    pub fn perspective(origin: MemoryId) -> Self {
        Self::new(
            MemoryKind::Perspective,
            EdgeEndpoint::memory(proxiima_core::MemoryKind::Abstraction, origin),
        )
    }

    fn new(kind: MemoryKind, origin: EdgeEndpoint) -> Self {
        Self {
            kind,
            origin,
            derivation: proxiima_core::AgentDerivationV1 {
                title: "test derivation".to_owned(),
                body: "test derivation".to_owned(),
                tags: Vec::new(),
                idempotency_key: None,
                model_id: "test".to_owned(),
                client_name: "test".to_owned(),
                client_version: "1".to_owned(),
            },
        }
    }

    /// The derivation's title and body.
    #[must_use]
    pub fn text(mut self, title: &str, body: &str) -> Self {
        title.clone_into(&mut self.derivation.title);
        body.clone_into(&mut self.derivation.body);
        self
    }

    /// The derivation's tags.
    #[must_use]
    pub fn tags(mut self, tags: &[&str]) -> Self {
        self.derivation.tags = tags.iter().map(|tag| (*tag).to_owned()).collect();
        self
    }

    /// Write the derived memory under `owner`.
    ///
    /// # Errors
    ///
    /// The storage error the write refuses with.
    pub async fn create(
        self,
        pg: &PgStorage,
        owner: OwnerId,
    ) -> Result<FactIngestOutcome, StorageError> {
        use proxiima_core::AbstractionPayload as _;
        let mut command = TestMemory::fact().command;
        command.schema_id = proxiima_core::AgentDerivationV1::schema_id();
        command.lexical_language =
            Some(proxiima_core::lexical_language::LEXICAL_LANGUAGE_DEPLOYMENT_DEFAULT.to_owned());
        command.kind = self.kind;
        command.additional_references = vec![self.origin];
        let payload = match self.kind {
            MemoryKind::Perspective => proxiima_core::SidecarPayload::perspective(self.derivation),
            _ => proxiima_core::SidecarPayload::abstraction(self.derivation),
        };
        let authorized = proxiima_core::verbs::fact_ingest::AuthorizedFactWrite::new_for_tests(
            OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact),
            command,
            None,
            Vec::new(),
        )
        .with_sidecar_payloads_for_tests(vec![payload]);
        pg.ingest_authorized_fact(&authorized, &proxiima_core::WriteSpaces::declined())
            .await
    }
}

/// Store `cursor` as `owner`'s cursor for `source`, the way a host checkpoint
/// does (`crate::verbs::source_cursors::store_source_cursor`). An existing
/// cursor for the same source is replaced.
///
/// # Errors
///
/// Storage errors from the write.
pub async fn create_source_cursor(
    pool: &sqlx::PgPool,
    owner: OwnerId,
    source: &str,
    cursor: Vec<u8>,
) -> Result<(), StorageError> {
    let permit = OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact);
    crate::verbs::source_cursors::store_source_cursor(
        pool,
        &permit,
        source,
        &proxiima_core::Cursor::from_bytes(cursor),
    )
    .await
}

/// Record `remote`, a memory of another store, as an origin of `memory` the
/// way a derive that names one does
/// (`crate::verbs::derive_append::record_external_edges`).
///
/// # Errors
///
/// Storage errors from the write.
pub async fn create_external_origin(
    pool: &sqlx::PgPool,
    memory: MemoryId,
    remote: Uuid,
) -> Result<(), StorageError> {
    let mut tx = pool
        .begin()
        .await
        .map_err(|err| StorageError::Unavailable(err.to_string()))?;
    let outcome = crate::verbs::derive_append::DerivedOutcome {
        memory_id: memory,
        idempotent_replay: false,
        forgotten: false,
        displaced: None,
    };
    crate::verbs::derive_append::record_external_edges(&mut tx, &outcome, &[remote], &[]).await?;
    tx.commit()
        .await
        .map_err(|err| StorageError::Unavailable(err.to_string()))
}

/// Open an independent raw migration-scoped transaction for tests that run
/// raw SQL directly. A live [`crate::PgMigrationSession`] has no raw exit.
///
/// # Errors
///
/// Refuses enforcing databases unless the migration connection has effective
/// ownership of every application table and view and obeys `FORCE RLS` itself.
pub async fn begin_migration_transaction_for_tests(
    connection: &mut sqlx::PgConnection,
) -> Result<sqlx::Transaction<'_, sqlx::Postgres>, StorageError> {
    crate::platform_scope::begin_migration_transaction_raw(connection).await
}

/// Install `schema.table` as a memory sidecar of `spiice_id`, keyed to the
/// memory by `memory_key`, the way a spiice migration does
/// (`proxiima_core.install_sidecar`): the foreign key, the surface row, the
/// integrity triggers and owner row security. `platform` is a pool of the
/// platform role, which owns the table.
///
/// # Errors
///
/// Storage errors from the migration transaction or the installer.
pub async fn install_sidecar(
    platform: &sqlx::PgPool,
    schema: &str,
    table: &str,
    spiice_id: &str,
    memory_key: &str,
) -> Result<(), StorageError> {
    let mut conn = platform
        .acquire()
        .await
        .map_err(|err| StorageError::Unavailable(err.to_string()))?;
    let mut tx = begin_migration_transaction_for_tests(&mut conn).await?;
    sqlx::query("SELECT proxiima_core.install_sidecar($1, $2, $3, memory_key => $4)")
        .bind(schema)
        .bind(table)
        .bind(spiice_id)
        .bind(memory_key)
        .execute(tx.as_mut())
        .await
        .map_err(crate::error::map_err)?;
    tx.commit()
        .await
        .map_err(|err| StorageError::Unavailable(err.to_string()))
}

/// The owner `memory` is stored under, as the administrator sees it: what a
/// refused or completed transfer leaves behind.
///
/// # Errors
///
/// Storage errors from the read, and `NotFound` for an unknown memory.
pub async fn memory_owner(pool: &sqlx::PgPool, memory: MemoryId) -> Result<OwnerId, StorageError> {
    sqlx::query_scalar::<_, Uuid>(
        "SELECT owner_id FROM proxiima_core.memory_including_forgotten WHERE t = $1",
    )
    .bind(memory.into_inner())
    .fetch_optional(pool)
    .await
    .map_err(crate::error::map_err)?
    .map(OwnerId::new)
    .ok_or(StorageError::NotFound)
}

/// The author category a Goal write recorded in its replay identity
/// (`user`, `system_operator`, `system_tool` or `external`): the part of the
/// authorship the store keeps. `goal` is the version the write produced.
///
/// # Errors
///
/// Storage errors from the read, and `NotFound` when the write left no
/// declaration or its declaration names no author.
pub async fn goal_authorship_category(
    pool: &sqlx::PgPool,
    goal: proxiima_core::GoalId,
) -> Result<String, StorageError> {
    fn find(value: &serde_json::Value) -> Option<String> {
        match value {
            serde_json::Value::Object(map) => map
                .get("authorship")
                .and_then(|author| author.as_str().map(str::to_owned))
                .or_else(|| map.values().find_map(find)),
            _ => None,
        }
    }
    let declaration = sqlx::query_scalar::<_, sqlx::types::Json<serde_json::Value>>(
        "SELECT declaration FROM proxiima_core.goal_replay_declaration WHERE goal_t = $1",
    )
    .bind(goal.into_inner())
    .fetch_optional(pool)
    .await
    .map_err(crate::error::map_err)?
    .ok_or(StorageError::NotFound)?;
    find(&declaration.0).ok_or(StorageError::NotFound)
}

/// One owner export stream, parsed back for assertions.
///
/// [`Self::parse`] is a stream reader: it accepts only a complete stream —
/// a header first, one trailer last, every exportable surface either as rows
/// or as its empty marker, and trailer counts equal to the records emitted —
/// so a cut stream is refused rather than read as a smaller owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedOwnerExport {
    pub header: proxiima_core::owner_inverse::OwnerExportHeader,
    /// Every streamed surface, in stream order, with its rows in stream
    /// order; a surface that streamed its empty marker maps to no rows.
    pub tables: std::collections::BTreeMap<String, Vec<serde_json::Value>>,
    /// The surfaces in the order the stream named them.
    pub table_order: Vec<String>,
    pub edges: Vec<proxiima_core::owner_inverse::OwnerExportPin>,
    pub trailer: proxiima_core::owner_inverse::OwnerExportTrailer,
}

impl ParsedOwnerExport {
    /// Parse and check one complete JSON Lines owner export, through the
    /// engine's own reader ([`proxiima_core::owner_inverse::OwnerExportStream`]).
    ///
    /// # Errors
    ///
    /// Returns why the bytes are not one complete stream.
    pub fn parse(bytes: &[u8]) -> Result<Self, proxiima_core::owner_inverse::OwnerImportRefusal> {
        let stream = proxiima_core::owner_inverse::OwnerExportStream::parse(bytes)?;
        Ok(Self {
            header: stream.header().clone(),
            tables: stream.surfaces().iter().cloned().collect(),
            table_order: stream
                .surfaces()
                .iter()
                .map(|(table, _)| table.clone())
                .collect(),
            edges: stream.pins().to_vec(),
            trailer: stream.trailer().clone(),
        })
    }

    /// The exported owner.
    #[must_use]
    pub fn owner(&self) -> OwnerId {
        self.header.owner
    }

    /// The rows streamed for `table`, or none.
    #[must_use]
    pub fn table(&self, table: &str) -> &[serde_json::Value] {
        self.tables.get(table).map_or(&[], Vec::as_slice)
    }

    /// The trailer's count under `key`, or zero.
    #[must_use]
    pub fn count(&self, key: &str) -> usize {
        self.trailer.count(key)
    }

    /// The trailer's counts.
    #[must_use]
    pub fn counts(&self) -> &std::collections::BTreeMap<String, usize> {
        &self.trailer.counts
    }
}

/// Export `auth`'s owner through `port` into memory and parse the stream.
///
/// # Errors
///
/// Returns the export's error.
///
/// # Panics
///
/// Panics when the export succeeded but its stream is not complete.
pub async fn export_owner_for_assertions(
    port: &dyn proxiima_core::storage_ports::OwnerInversePort,
    auth: &proxiima_core::owner_inverse::ExportAuthorization,
    surfaces: &proxiima_core::owner_inverse::OwnerSurfaces,
) -> Result<ParsedOwnerExport, StorageError> {
    let mut bytes = Vec::new();
    port.export_owner(auth, surfaces, &mut bytes).await?;
    Ok(ParsedOwnerExport::parse(&bytes).expect("a successful export streams a complete export"))
}

/// A caller's Goal request key.
///
/// # Panics
///
/// When `key` is not a valid idempotency key.
#[must_use]
pub fn goal_request_key(key: &str) -> crate::verbs::goal_timeseries::GoalRequestKey {
    crate::verbs::goal_timeseries::GoalRequestKey::Caller(
        proxiima_core::verbs::goal_write::IdempotencyKey::new(key.to_owned())
            .expect("a fixture names a valid key"),
    )
}
