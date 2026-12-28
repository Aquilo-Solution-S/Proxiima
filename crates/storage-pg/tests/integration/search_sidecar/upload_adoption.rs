//! Migration 0080 gives `core/upload-v1` a sidecar. An upload written before
//! it has neither the sidecar row nor the stamp that names it, and every read
//! of it would be refused. The migration adopts it.

use super::*;
use proxiima_core::read_models::MemorySchemaSpec;
use proxiima_core::storage::MemoryGraphIdentity;
use proxiima_core::storage_ports::MemoryInspectPort;
use proxiima_core::verbs::fact_ingest::FactWriteCommand;
use proxiima_core::verbs::query::QueryRequest;
use proxiima_core::{FactPayload as _, UploadV1};
use proxiima_storage_pg::test_fixtures::{TestMemory, undo_upload_sidecar};

/// An upload as the code before the sidecar wrote it: no sidecar row, no
/// stamp, no language, and a completed upload row beside its cited blob. A
/// forgotten upload has lost that row, which the blob sweep deletes with the
/// blob.
async fn old_upload(
    pg: &PgStorage,
    owner: OwnerId,
    filename: &str,
    forgotten: bool,
) -> Result<Uuid, Box<dyn std::error::Error>> {
    let payload = UploadV1 {
        filename: filename.to_owned(),
        mime: "application/pdf".to_owned(),
        byte_len: 7,
        content_hash: Uuid::now_v7().simple().to_string(),
    };
    let hash = *blake3::hash(filename.as_bytes()).as_bytes();
    // The citation requires the upload it cites.
    sqlx::query(
        "INSERT INTO proxiima_core.blob_uploads
             (owner_id, bucket, object_store, object_key, filename, mime, expected_byte_len,
              status, content_hash, sha256, expires_at, completed_at)
         VALUES ($1, 'bucket', 's3:aws/bucket', $2, $3, 'application/pdf', 7,
                 'completed', $4, $4, now() + interval '1 hour', now())",
    )
    .bind(owner.into_inner())
    .bind(format!("objects/{filename}"))
    .bind(filename)
    .bind(hash.to_vec())
    .execute(pg.pool_for_tests())
    .await?;
    let written = TestMemory::from_command(FactWriteCommand::from_payload("core/upload", &payload))
        .cites("core/uploaded-blob-v1", hash)
        .create(pg, owner)
        .await?;
    let blob_id = written.cited_object_id.ok_or("the upload cites its blob")?;
    let settle = if forgotten {
        "DELETE FROM proxiima_core.blob_uploads WHERE content_hash = $1 AND $2::uuid IS NOT NULL"
    } else {
        "UPDATE proxiima_core.blob_uploads SET blob_id = $2 WHERE content_hash = $1"
    };
    sqlx::query(settle)
        .bind(hash.to_vec())
        .bind(blob_id)
        .execute(pg.pool_for_tests())
        .await?;
    Ok(written.memory_id.into_inner())
}

#[tokio::test]
async fn uploads_written_before_the_sidecar_are_adopted_by_its_migration() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let (runtime_url, platform_url) = proxiima_pg_testkit::split_role_urls(&db_name).await?;
        let migration = PgMigrationStorage::connect_with_config(
            &platform_url,
            PgPoolConfig::default(),
            PgTuning::default(),
        )
        .await?;
        migration.run_migrations().await?;
        migration.initialize_store_number(1).await?;
        let scope = PgPlatformScope::new(
            sqlx::PgPool::connect(&platform_url).await?,
            &["proxiima_core"],
        )
        .await?;
        let pg = PgStorage::connect_with_config(
            &runtime_url,
            PgPoolConfig::default(),
            PgTuning::default(),
            scope,
            1,
        )
        .await?
        .with_admin_pool_for_tests(sqlx::PgPool::connect(&db_url(&db_name)).await?);
        let admin = pg.pool_for_tests();
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        create_user(admin, owner.as_user()).await?;
        let kept_upload = old_upload(&pg, owner, "oven-plan.pdf", false).await?;
        // Its upload row went with its blob when it was forgotten: the name is gone.
        let forgotten_upload = old_upload(&pg, owner, "forgotten.pdf", true).await?;

        // The store as the migration finds it: before 0080, with the
        // definitions of the release that wrote the uploads.
        let mut tx = admin.begin().await?;
        undo_upload_sidecar(&mut tx).await?;
        sqlx::query("DELETE FROM public._sqlx_migrations WHERE version = 80")
            .execute(&mut *tx)
            .await?;
        sqlx::query("DROP FUNCTION proxiima_core.definitions_applied()")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        let stamps: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM proxiima_core.memory WHERE cardinality(sidecar_tables) > 0
                AND schema_id = 'core/upload-v1'",
        )
        .fetch_one(admin)
        .await?;
        assert_eq!(stamps, 0, "the uploads are in the old shape");

        migration.run_migrations().await?;

        let specs = vec![MemorySchemaSpec::new(
            EntityKind::Fact,
            UploadV1::schema_id(),
            SchemaVersion::new(UploadV1::SCHEMA_VERSION),
            UploadV1::sidecar_table().map(str::to_owned),
        )];
        let scope = owner_scope_for_tests(&[owner]);
        let filename = |snapshot: &proxiima_core::read_models::MemorySnapshot| {
            snapshot
                .payload
                .as_ref()
                .and_then(|payload| payload.downcast_ref::<UploadV1>())
                .map(|upload| upload.filename.clone())
        };
        let one = pg
            .load_memory_by_id(Some(&scope), MemoryId::new(kept_upload), &specs)
            .await?
            .ok_or("the entry read answers the adopted upload")?;
        assert_eq!(filename(&one).as_deref(), Some("oven-plan.pdf"));
        let batch = pg
            .load_memories_by_ids(
                Some(&scope),
                &[owner],
                &[MemoryId::new(kept_upload), MemoryId::new(forgotten_upload)],
                &specs,
            )
            .await?;
        let mut names: Vec<_> = batch.iter().map(filename).collect();
        names.sort();
        assert_eq!(names, [Some(String::new()), Some("oven-plan.pdf".into())]);
        let identities: Vec<_> = [kept_upload, forgotten_upload]
            .into_iter()
            .map(|id| MemoryGraphIdentity {
                memory_id: MemoryId::new(id),
                owner,
                kind: EntityKind::Fact,
                schema_id: UploadV1::schema_id(),
            })
            .collect();
        let graph = pg
            .load_memory_graph_payloads(Some(&scope), &identities, &specs, true, &[])
            .await?;
        assert_eq!(graph.len(), 2, "the graph read answers both uploads");
        let mut request = QueryRequest::readable();
        request.include_payloads = true;
        let listed = pg
            .query_memories(Some(&scope), &[owner], &request, &specs)
            .await?;
        assert_eq!(listed.memories.len(), 2, "the listing answers both uploads");

        let found = pg
            .search_memories(
                Some(&scope),
                &search_req(owner, "oven-plan"),
                &[core_projection("core/upload-v1")],
            )
            .await?;
        assert_eq!(
            found
                .results
                .iter()
                .map(|hit| hit.memory_id.into_inner())
                .collect::<Vec<_>>(),
            [kept_upload],
            "the adopted upload is found by its name; the forgotten one has none"
        );
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("upload adoption failed");
}
