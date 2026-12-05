//! Export projects pins from memory rows; no reconstructed Edge table.
#![allow(clippy::doc_markdown, clippy::too_many_lines)]

use proxiima_core::owner_inverse::{
    ExportAuthorization, OwnerExportPin, OwnerExportPinKind, OwnerExportTarget, OwnerSurfaces,
};
use proxiima_core::storage_ports::FactIngestPort;
use proxiima_core::storage_ports::{MemoryAuthoringPort, OwnerInversePort, OwnerWritePermit};
use proxiima_core::verbs::fact_ingest::FactWriteCommand;
use proxiima_core::{
    AccessCeiling, EdgeEndpoint, GoalAccess, MemoryId, MemoryKind, OwnerId, Role, SchemaId,
    SchemaVersion, UserId,
};
use proxiima_pg_testkit::{db_url, drop_db};
use proxiima_storage_pg::PgStorage;
use proxiima_storage_pg::test_fixtures::{
    TestGoal, create_content, create_core_db, export_owner_for_assertions as export,
    insert_goal_grant,
};
use uuid::Uuid;

/// The five sidecar legs exactly as the engine assembles them: from the
/// frozen spiice registry. Passing empty slices here would silently skip
/// the owner-pinned leg, which is the difference these tests exist to
/// measure.
fn contract_sidecar_tables() -> OwnerSurfaces {
    OwnerSurfaces::for_registry(&proxiima_core::SpiiceRegistry::new().freeze_or_panic_for_tests())
}

/// The two synthetic citation surfaces, declared exactly as a spiice would:
/// keyed on a blob under a column of their own naming, carrying no `owner_id`
/// of their own, so the generated statement reaches the owner through
/// `proxiima_core.blob`.
fn citation_surfaces() -> OwnerSurfaces {
    use proxiima_core::spiice::{
        CounterRule, EraseRule, ExportRule, ForgetRule, KeyShape, Surface, TransferRule,
    };
    const fn citation(table: &'static str, column: &'static str) -> Surface {
        Surface {
            table,
            key: KeyShape::BlobId { column },
            owner_column: None,
            transfer: TransferRule::StaysOnKey,
            erase: EraseRule::ByKey,
            export: ExportRule::Rows,
            import: proxiima_core::spiice::ImportRule::Taken,
            forget: ForgetRule::Keep {
                why: "a citation outlives the Fact that made it",
            },
            lexical_language_column: None,
            counter: CounterRule::Counted("sidecar_rows"),
            completeness: None,
        }
    }
    OwnerSurfaces::from_surfaces(vec![
        citation("proxiima_core.test_cited_object_v1", "cited_object_id"),
        citation("proxiima_core.test_cited_span_v1", "span_blob_id"),
    ])
}

fn draft(kind: MemoryKind, refs: Vec<Uuid>, origins: Vec<Uuid>) -> FactWriteCommand {
    FactWriteCommand {
        schema_id: SchemaId::new(format!("export/{}", kind.entity_kind().as_str())),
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
        additional_references: origins
            .into_iter()
            .map(|t| EdgeEndpoint::memory(proxiima_core::MemoryKind::Fact, MemoryId::new(t)))
            .collect(),
        refs,
        blob_id: None,
        kind,
        request: None,
    }
}

#[tokio::test]
async fn export_edges_are_the_pins_already_on_memory() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        let permit = OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact);

        let leaf = pg
            .ingest_fact_atomic(&permit, &draft(MemoryKind::Fact, vec![], vec![]), None)
            .await?;
        let derived = pg
            .ingest_fact_atomic(
                &permit,
                &draft(
                    MemoryKind::Abstraction,
                    vec![],
                    vec![leaf.memory_id.into_inner()],
                ),
                None,
            )
            .await?;

        let auth =
            ExportAuthorization::new_for_tests(OwnerExportTarget::PersonalOwner { user_id: user });
        let bundle = export(&pg, &auth, &contract_sidecar_tables()).await?;
        assert_eq!(bundle.count("proxiima_core.memory"), 2);
        let writer = permit.owner_scope().expect("sealed fixture scope").writer();
        for row in &bundle.tables["proxiima_core.memory"] {
            assert_eq!(row["by"].as_str(), Some(writer.by.to_string()).as_deref());
            assert!(row["via"].is_null());
        }
        assert_eq!(bundle.count("edges"), 1);
        assert_eq!(
            bundle.edges,
            [OwnerExportPin {
                source_t: derived.memory_id.into_inner(),
                target_t: leaf.memory_id.into_inner(),
                kind: OwnerExportPinKind::Origin,
            }],
            "pin kind follows the origins array, not an Edge table"
        );
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("export pin projection failed");
}

fn sketched(kind: MemoryKind, text: &str) -> FactWriteCommand {
    let mut command = draft(kind, vec![], vec![]);
    command.rendered_text = Some(text.to_owned());
    command
}

/// A forgotten admission is a `memory` row with `forgotten_at` set (#488), so
/// the bundle carries it with the live ones, marked, and its sketch with it.
/// No storage locator of any kind enters the bundle.
#[tokio::test]
async fn export_carries_forgotten_rows_and_sketches() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        let permit = OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact);
        let pool = pg.pool_for_tests();

        let hot = pg
            .ingest_fact_atomic(&permit, &sketched(MemoryKind::Fact, "Still hot"), None)
            .await?;
        let forgotten = pg
            .ingest_fact_atomic(&permit, &sketched(MemoryKind::Fact, "Forgotten\nbody"), None)
            .await?;
        let forgotten_t = forgotten.memory_id.into_inner();
        MemoryAuthoringPort::forget_memory(&pg, &permit, forgotten.memory_id).await?;

        // A neighbour owner's forgotten admission and sketch must not appear.
        let other = OwnerId::from(UserId::new(Uuid::now_v7()));
        let other_permit = OwnerWritePermit::new_for_tests(other, MemoryKind::Fact);
        let neighbour = pg
            .ingest_fact_atomic(&other_permit, &sketched(MemoryKind::Fact, "Not yours"), None)
            .await?;
        MemoryAuthoringPort::forget_memory(&pg, &other_permit, neighbour.memory_id).await?;

        // Populate the internal hard-erase witness while the owner still has
        // exportable rows. The witness is database metadata, never a public
        // table in the owner bundle.
        let witnessed_t = Uuid::now_v7();
        let witnessed_handle = Uuid::now_v7();
        // Raw INSERT on purpose: the ordinary write adds a sketch row, which the sketch count below pins
        sqlx::query(
            "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
             VALUES ($1, 'fact', 'core/test-fact-v1', $2, $3)",
        )
        .bind(witnessed_handle)
        .bind(owner.into_inner())
        .bind(witnessed_t)
        .execute(pool)
        .await?;
        // Raw INSERT on purpose: the ordinary write adds a sketch row, which the sketch count below pins
        sqlx::query(
            "INSERT INTO proxiima_core.memory (handle, t, kind, owner_id, schema_id, occurred_at, \"by\", via)
             VALUES ($1, $2, 'fact', $3, 'core/test-fact-v1', uuid_extract_timestamp($2), '00000000-0000-0000-0000-000000000509'::uuid, NULL)",
        )
        .bind(witnessed_handle)
        .bind(witnessed_t)
        .bind(owner.into_inner())
        .execute(pool)
        .await?;
        sqlx::query("DELETE FROM proxiima_core.memory WHERE t = $1")
            .bind(witnessed_t)
            .execute(pool)
            .await?;
        let witness_kind: String = sqlx::query_scalar(
            "SELECT kind::text FROM proxiima_core.erased_pin_target WHERE t = $1",
        )
        .bind(witnessed_t)
        .fetch_one(pool)
        .await?;
        assert_eq!(witness_kind, "fact");

        // A completed upload names where its bytes live (bucket, object key,
        // etag). The export carries the upload row, never those locators.
        // Raw INSERT: no write path for blob reachable from test fixtures; only a citation admission writes one, and it adds a memory
        let upload_blob: Uuid = sqlx::query_scalar(
            "INSERT INTO proxiima_core.blob (owner_id, schema_id, content_hash)
             VALUES ($1, 'opaque/archive-v1', $2)
             RETURNING blob_id",
        )
        .bind(owner.into_inner())
        .bind(vec![5u8; 32])
        .fetch_one(pool)
        .await?;
        // Raw INSERT: no write path for blob_uploads reachable from test fixtures
        sqlx::query(
            "INSERT INTO proxiima_core.blob_uploads
                (owner_id, bucket, object_store, object_key, filename, mime, expected_byte_len, status,
                 blob_id, sha256, etag, expires_at, completed_at, content_hash)
             VALUES ($1, 'leak-scan-bucket', 's3:aws/leak-scan-bucket', 'uploads/leak-scan-object', 'a.zip',
                     'application/zip', 3, 'completed', $2, $3, 'leak-scan-etag',
                     now() + interval '1 hour', now(), $3)",
        )
        .bind(owner.into_inner())
        .bind(upload_blob)
        .bind(vec![5u8; 32])
        .execute(pool)
        .await?;

        let auth =
            ExportAuthorization::new_for_tests(OwnerExportTarget::PersonalOwner { user_id: user });
        let bundle = export(&pg, &auth, &contract_sidecar_tables()).await?;

        assert_eq!(
            bundle.count("proxiima_core.memory"),
            2,
            "the forgotten admission stays in memory, and only the owner's are exported"
        );
        let mut marked: Vec<(String, bool)> = bundle
            .table("proxiima_core.memory")
            .iter()
            .map(|row| {
                (
                    row["t"].as_str().unwrap_or_default().to_owned(),
                    !row["forgotten_at"].is_null(),
                )
            })
            .collect();
        marked.sort();
        let mut expected = vec![
            (hot.memory_id.into_inner().to_string(), false),
            (forgotten_t.to_string(), true),
        ];
        expected.sort();
        assert_eq!(marked, expected, "the forgotten row carries forgotten_at");
        let uploads = bundle.table("proxiima_core.blob_uploads");
        assert_eq!(uploads.len(), 1, "the completed upload is exported");
        assert_eq!(uploads[0]["status"].as_str(), Some("completed"));
        let mut upload_fields: Vec<&str> = uploads[0]
            .as_object()
            .expect("upload export row is an object")
            .keys()
            .map(String::as_str)
            .collect();
        upload_fields.sort_unstable();
        assert_eq!(
            upload_fields,
            vec![
                "aborted_at",
                "blob_id",
                "completed_at",
                "content_hash",
                "expected_byte_len",
                "expires_at",
                "filename",
                "mime",
                "mounted_from_upload_id",
                "sha256",
                "status",
                "upload_id",
            ],
            "the upload export is a stable allowlist without bucket, object_key, etag \
             or error_message"
        );
        // Acceptance 4 of #478: no storage locator anywhere in the bundle.
        let whole = serde_json::to_value(&bundle.tables)?;
        let mut leaks = Vec::new();
        storage_locators(&whole, "$", &mut leaks);
        assert!(leaks.is_empty(), "storage locators in the bundle: {leaks:?}");
        for locator in ["leak-scan-bucket", "uploads/leak-scan-object", "leak-scan-etag"] {
            assert!(
                !serde_json::to_string(&whole)?.contains(locator),
                "the upload locator {locator} leaked into the bundle"
            );
        }

        let sketches = bundle.table("proxiima_core.sketch");
        assert_eq!(
            bundle.count("proxiima_core.sketch"),
            2,
            "forget keeps the sketch (#488 S14); the neighbour's is not exported"
        );
        let mut texts: Vec<(String, String)> = sketches
            .iter()
            .map(|row| {
                (
                    row["t"].as_str().unwrap_or_default().to_owned(),
                    row["text"].as_str().unwrap_or_default().to_owned(),
                )
            })
            .collect();
        texts.sort();
        let mut expected_texts = vec![
            (hot.memory_id.into_inner().to_string(), "Still hot".to_owned()),
            (forgotten_t.to_string(), "Forgotten".to_owned()),
        ];
        expected_texts.sort();
        assert_eq!(texts, expected_texts);
        assert!(
            sketches[0].get("search_tsv").is_none(),
            "the sketch allowlist names four columns; the generated lexical index \
             is not one of them: {:?}",
            sketches[0]
        );
        assert!(
            !bundle.tables.contains_key("proxiima_core.erased_pin_target"),
            "populated erased-target witnesses never enter the public export"
        );
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("forgotten/sketch export test failed");
}

/// A citation is the `proxiima_core.blob` row a Fact names, so citation
/// sidecar tables key on `blob_id` and are owner-filtered through
/// `blob.owner_id`. Export must act on the registered table lists it receives:
/// discarding them drops a spiice's typed cited-object payloads from the
/// bundle.
#[tokio::test]
async fn export_carries_registered_citation_sidecar_rows() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        let pool = pg.pool_for_tests();

        // No core payload registers a citation sidecar, so the coverage is a
        // synthetic registration: the export takes the table lists as
        // arguments, exactly as a spiice's frozen registry supplies them.
        sqlx::query(
            "CREATE TABLE proxiima_core.test_cited_object_v1 (
                 cited_object_id uuid PRIMARY KEY
                     REFERENCES proxiima_core.blob (blob_id),
                 body text NOT NULL
             )",
        )
        .execute(pool)
        .await?;
        sqlx::query(
            "CREATE TABLE proxiima_core.test_cited_span_v1 (
                 span_blob_id uuid PRIMARY KEY
                     REFERENCES proxiima_core.blob (blob_id),
                 page_from integer NOT NULL
             )",
        )
        .execute(pool)
        .await?;
        sqlx::query("GRANT ALL PRIVILEGES ON TABLE proxiima_core.test_cited_object_v1, proxiima_core.test_cited_span_v1 TO PUBLIC")
            .execute(pool)
            .await?;

        let other = OwnerId::from(UserId::new(Uuid::now_v7()));
        for (holder, schema, seed, body, page) in [
            (owner, "core/cited-v1", 7u8, "mine", 4),
            (other, "core/cited-v1", 9u8, "not mine", 11),
        ] {
            let permit = OwnerWritePermit::new_for_tests(holder, MemoryKind::Fact);
            pg.ingest_fact_atomic(&permit, &draft(MemoryKind::Fact, vec![], vec![]), None)
                .await?;
            // Raw INSERT: no write path for blob reachable from test fixtures; only a citation admission writes one, and it adds a memory
            let blob_id: Uuid = sqlx::query_scalar(
                "INSERT INTO proxiima_core.blob (owner_id, schema_id, content_hash)
                 VALUES ($1, $2, $3)
                 RETURNING blob_id",
            )
            .bind(holder.into_inner())
            .bind(schema)
            .bind(vec![seed; 32])
            .fetch_one(pool)
            .await?;
            // Raw INSERT: no write path for test_cited_object_v1 reachable from test fixtures; the test creates it
            sqlx::query(
                "INSERT INTO proxiima_core.test_cited_object_v1 (cited_object_id, body)
                 VALUES ($1, $2)",
            )
            .bind(blob_id)
            .bind(body)
            .execute(pool)
            .await?;
            // Raw INSERT: no write path for test_cited_span_v1 reachable from test fixtures; the test creates it
            sqlx::query(
                "INSERT INTO proxiima_core.test_cited_span_v1
                     (span_blob_id, page_from)
                 VALUES ($1, $2)",
            )
            .bind(blob_id)
            .bind(page)
            .execute(pool)
            .await?;
        }

        let auth =
            ExportAuthorization::new_for_tests(OwnerExportTarget::PersonalOwner { user_id: user });
        let bundle = export(&pg, &auth, &citation_surfaces()).await?;

        let tables: Vec<&str> = bundle.tables.keys().map(String::as_str).collect();
        assert_eq!(
            tables,
            vec![
                "proxiima_core.test_cited_object_v1",
                "proxiima_core.test_cited_span_v1"
            ],
            "the bundle carries exactly the declared surfaces"
        );
        let span = bundle.table("proxiima_core.test_cited_span_v1");
        let cited = bundle.table("proxiima_core.test_cited_object_v1");
        assert_eq!(span.len(), 1);
        assert_eq!(span[0]["page_from"].as_i64(), Some(4));
        assert_eq!(cited.len(), 1);
        assert_eq!(
            cited[0]["body"].as_str(),
            Some("mine"),
            "the join filters on blob.owner_id"
        );
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("citation sidecar export test failed");
}

/// Opaque CitedObject schemas deliberately have no registered sidecar. Their
/// `blob` row is therefore the only portable record of schema and content
/// identity; export must include it without leaking a neighbouring owner's row.
#[tokio::test]
async fn export_carries_owner_scoped_opaque_blob_metadata() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        let other = OwnerId::from(UserId::new(Uuid::now_v7()));
        let pool = pg.pool_for_tests();

        for holder in [owner, other] {
            let permit = OwnerWritePermit::new_for_tests(holder, MemoryKind::Fact);
            pg.ingest_fact_atomic(&permit, &draft(MemoryKind::Fact, vec![], vec![]), None)
                .await?;
        }

        // Raw INSERT: no write path for blob reachable from test fixtures; only a citation admission writes one, and it adds a memory
        let blob_id: Uuid = sqlx::query_scalar(
            "INSERT INTO proxiima_core.blob (owner_id, schema_id, content_hash)
             VALUES ($1, 'opaque/archive-v1', $2)
             RETURNING blob_id",
        )
        .bind(owner.into_inner())
        .bind(vec![7u8; 32])
        .fetch_one(pool)
        .await?;
        // Raw INSERT: no write path for blob reachable from test fixtures; only a citation admission writes one, and it adds a memory
        sqlx::query(
            "INSERT INTO proxiima_core.blob (owner_id, schema_id, content_hash)
             VALUES ($1, 'opaque/archive-v1', $2)",
        )
        .bind(other.into_inner())
        .bind(vec![9u8; 32])
        .execute(pool)
        .await?;

        let auth =
            ExportAuthorization::new_for_tests(OwnerExportTarget::PersonalOwner { user_id: user });
        let bundle = export(&pg, &auth, &contract_sidecar_tables()).await?;

        assert_eq!(bundle.count("proxiima_core.blob"), 1);
        let blobs = bundle.table("proxiima_core.blob");
        assert_eq!(blobs.len(), 1);
        let blob = &blobs[0];
        assert_eq!(
            blob["blob_id"].as_str(),
            Some(blob_id.to_string()).as_deref()
        );
        assert_eq!(blob["schema_id"].as_str(), Some("opaque/archive-v1"));
        assert_eq!(
            blob["content_hash"].as_str(),
            Some(format!("\\x{}", "07".repeat(32))).as_deref()
        );
        let mut fields: Vec<&str> = blob
            .as_object()
            .expect("blob export row is an object")
            .keys()
            .map(String::as_str)
            .collect();
        fields.sort_unstable();
        assert_eq!(
            fields,
            vec!["blob_id", "content_hash", "schema_id"],
            "the blob export is a stable allowlist"
        );
        assert!(
            bundle.table("proxiima_core.agent_note_v1").is_empty(),
            "an opaque schema registers no sidecar, so its declared families stay empty"
        );
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("opaque blob export test failed");
}

/// The bundle carries EXACTLY the surfaces the contracts declare
/// exportable — including the ones that came back empty.
///
/// `OwnerExportRecord`'s own doc states that invariant, and the differential
/// harness cannot check it: it strips empty sections before comparing,
/// deliberately, because its goldens were captured from a corpus and a corpus
/// writes what it writes. So a surface dropped from the generator's loop simply
/// stops being exported, with nothing in the workspace failing — the exact
/// failure the "declaration generates the statement" argument is supposed to
/// make impossible.
///
/// A FRESH owner is the right subject. Every table is empty, so the only
/// thing the assertion can be measuring is which surfaces the generator
/// visited; a seeded owner would let a present-but-unwritten table hide
/// behind a present-and-empty one.
///
/// This is the spiice-#0 half. The full-registry half, where the code
/// spiice's surfaces are visible too, is in `crates/proxiima`.
#[tokio::test]
async fn the_bundle_carries_every_exportable_surface_even_when_empty() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let surfaces = contract_sidecar_tables();
        let expected: std::collections::BTreeSet<&str> = surfaces
            .surfaces()
            .iter()
            .filter(|surface| surface.export.carries_rows())
            .map(|surface| surface.table)
            .collect();
        assert!(
            expected.len() > 10,
            "spiice 0 declares more than ten exportable surfaces, got {}",
            expected.len()
        );

        let auth = ExportAuthorization::new_for_tests(OwnerExportTarget::PersonalOwner {
            user_id: UserId::new(Uuid::now_v7()),
        });
        let bundle = export(&pg, &auth, &surfaces).await?;
        let actual: std::collections::BTreeSet<&str> =
            bundle.tables.keys().map(String::as_str).collect();

        assert_eq!(
            actual,
            expected,
            "the bundle's tables must be exactly the declared exportable surfaces; \
             missing {:?}, unexpected {:?}",
            expected.difference(&actual).collect::<Vec<_>>(),
            actual.difference(&expected).collect::<Vec<_>>()
        );
        for table in &expected {
            assert!(
                bundle.table(table).is_empty(),
                "{table} should be empty for an owner that wrote nothing"
            );
            assert_eq!(
                bundle.count(table),
                0,
                "{table}'s count must be derived from its rows"
            );
        }
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("exportable surface completeness failed");
}

/// Every place a storage locator sits in a bundle: a key naming one, or a
/// string value pointing into the cold prefix.
fn storage_locators(value: &serde_json::Value, path: &str, out: &mut Vec<String>) {
    const LOCATOR_KEYS: [&str; 4] = ["object_key", "bucket", "cold_digest", "etag"];
    match value {
        serde_json::Value::Object(map) => {
            for (key, child) in map {
                let here = format!("{path}.{key}");
                if LOCATOR_KEYS.contains(&key.as_str()) {
                    out.push(here.clone());
                }
                storage_locators(child, &here, out);
            }
        }
        serde_json::Value::Array(items) => {
            for (index, child) in items.iter().enumerate() {
                storage_locators(child, &format!("{path}[{index}]"), out);
            }
        }
        serde_json::Value::String(text) if text.starts_with("cold/") => {
            out.push(format!("{path} = {text}"));
        }
        _ => {}
    }
}

/// What the erase deletes, the export carries (#478): an owner's content
/// rows are in the bundle, field by allowlisted field.
#[tokio::test]
async fn export_carries_the_owners_content_rows() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        let pool = pg.pool_for_tests();
        // Writing a Fact registers each owner, which content's FK needs.
        let permit = OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact);
        pg.ingest_fact_atomic(&permit, &draft(MemoryKind::Fact, vec![], vec![]), None)
            .await?;
        let neighbour = OwnerId::from(UserId::new(Uuid::now_v7()));
        let neighbour_permit = OwnerWritePermit::new_for_tests(neighbour, MemoryKind::Fact);
        pg.ingest_fact_atomic(
            &neighbour_permit,
            &draft(MemoryKind::Fact, vec![], vec![]),
            None,
        )
        .await?;
        let content_id = create_content(pool, owner, "core/test-abs-v1", [7_u8; 32]).await?;
        // A neighbour's content stays out.
        create_content(pool, neighbour, "core/test-abs-v1", [8_u8; 32]).await?;

        let auth =
            ExportAuthorization::new_for_tests(OwnerExportTarget::PersonalOwner { user_id: user });
        let bundle = export(&pg, &auth, &contract_sidecar_tables()).await?;
        let rows = bundle.table("proxiima_core.content");
        assert_eq!(rows.len(), 1, "the owner's content row, nobody else's");
        let mut fields: Vec<&str> = rows[0]
            .as_object()
            .expect("a row is an object")
            .keys()
            .map(String::as_str)
            .collect();
        fields.sort_unstable();
        assert_eq!(fields, ["content_hash", "content_id", "schema_id"]);
        assert_eq!(
            rows[0]["content_id"].as_str(),
            Some(content_id.to_string()).as_deref()
        );
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("content export failed");
}

#[tokio::test]
async fn export_carries_goal_controller_grants_only() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let controller_user = UserId::new(Uuid::now_v7());
        let controller = OwnerId::from(controller_user);
        let subject = OwnerId::from(UserId::new(Uuid::now_v7()));
        let other = OwnerId::from(UserId::new(Uuid::now_v7()));
        for owner in [controller, subject, other] {
            let permit = OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact);
            pg.ingest_fact_atomic(&permit, &draft(MemoryKind::Fact, vec![], vec![]), None)
                .await?;
        }
        let pool = pg.pool_for_tests();
        let goal = TestGoal::new("grant-owner")
            .create(&pg, controller)
            .await?
            .handle;
        let other_goal = TestGoal::new("grant-other")
            .create(&pg, other)
            .await?
            .handle;
        insert_goal_grant(
            pool,
            goal,
            subject.into_inner(),
            subject.into_inner(),
            Role::new(AccessCeiling::Abstraction, AccessCeiling::Fact)?
                .with_goals(GoalAccess::Reads),
        )
        .await?;
        insert_goal_grant(
            pool,
            other_goal,
            subject.into_inner(),
            subject.into_inner(),
            Role::new(AccessCeiling::Fact, AccessCeiling::None)?.with_goals(GoalAccess::Reads),
        )
        .await?;

        let auth = ExportAuthorization::new_for_tests(OwnerExportTarget::PersonalOwner {
            user_id: controller_user,
        });
        let bundle = export(&pg, &auth, &contract_sidecar_tables()).await?;
        let rows = bundle.table("proxiima_core.goal_access_grant");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["goal_handle"], goal.to_string());
        assert_eq!(rows[0]["subject_id"], subject.into_inner().to_string());
        assert!(rows[0].get("manage").is_some());
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("Goal controller grant export failed");
}

#[tokio::test]
async fn export_carries_source_owned_goal_publication_fields() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let source_user = UserId::new(Uuid::now_v7());
        let source = OwnerId::from(source_user);
        let controller = OwnerId::from(UserId::new(Uuid::now_v7()));
        let source_permit = OwnerWritePermit::new_for_tests(source, MemoryKind::Fact);
        let memory = pg
            .ingest_fact_atomic(
                &source_permit,
                &draft(MemoryKind::Fact, vec![], vec![]),
                None,
            )
            .await?
            .memory_id
            .into_inner();
        let controller_permit = OwnerWritePermit::new_for_tests(controller, MemoryKind::Fact);
        pg.ingest_fact_atomic(
            &controller_permit,
            &draft(MemoryKind::Fact, vec![], vec![]),
            None,
        )
        .await?;
        let pool = pg.pool_for_tests();
        let goal = TestGoal::new("publication-goal")
            .title("publication goal")
            .create(&pg, controller)
            .await?
            .handle;
        // Raw INSERT: no write path for goal_memory_publication reachable from test fixtures
        sqlx::query(
            "INSERT INTO proxiima_core.goal_memory_publication
                (goal_handle, memory_t, source_owner, source_generation,
                 controller_generation, permitted_use, published_by)
             VALUES ($1, $2, $3, 0, 0, 'read', $3)",
        )
        .bind(goal)
        .bind(memory)
        .bind(source.into_inner())
        .execute(pool)
        .await?;

        let auth = ExportAuthorization::new_for_tests(OwnerExportTarget::PersonalOwner {
            user_id: source_user,
        });
        let bundle = export(&pg, &auth, &contract_sidecar_tables()).await?;
        let rows = bundle.table("proxiima_core.goal_memory_publication");
        assert_eq!(rows.len(), 1);
        let mut fields: Vec<&str> = rows[0]
            .as_object()
            .expect("publication row is an object")
            .keys()
            .map(String::as_str)
            .collect();
        fields.sort_unstable();
        assert_eq!(
            fields,
            [
                "cited_upload_id",
                "controller_generation",
                "goal_handle",
                "memory_t",
                "permitted_use",
                "published_by",
                "source_generation",
                "source_owner",
            ]
        );
        assert_eq!(rows[0]["memory_t"], memory.to_string());
        assert_eq!(rows[0]["goal_handle"], goal.to_string());
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("source-owned Goal publication export failed");
}

/// A forgotten memory's pins stay in the graph: edges come from forgotten
/// rows as well as live ones (#478; since #488 both are `memory` rows).
#[tokio::test]
async fn a_forgotten_memorys_origins_and_refs_are_edges() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        let permit = OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact);

        let origin = pg
            .ingest_fact_atomic(&permit, &draft(MemoryKind::Fact, vec![], vec![]), None)
            .await?
            .memory_id
            .into_inner();
        let referenced = pg
            .ingest_fact_atomic(&permit, &draft(MemoryKind::Fact, vec![], vec![]), None)
            .await?
            .memory_id
            .into_inner();
        let derived = pg
            .ingest_fact_atomic(
                &permit,
                &draft(MemoryKind::Abstraction, vec![referenced], vec![origin]),
                None,
            )
            .await?
            .memory_id
            .into_inner();
        let abstraction_permit = OwnerWritePermit::new_for_tests(owner, MemoryKind::Abstraction);
        MemoryAuthoringPort::forget_memory(&pg, &abstraction_permit, MemoryId::new(derived))
            .await?;

        let auth =
            ExportAuthorization::new_for_tests(OwnerExportTarget::PersonalOwner { user_id: user });
        let bundle = export(&pg, &auth, &contract_sidecar_tables()).await?;
        let forgotten_rows = bundle
            .table("proxiima_core.memory")
            .iter()
            .filter(|row| {
                row["t"].as_str() == Some(derived.to_string().as_str())
                    && !row["forgotten_at"].is_null()
            })
            .count();
        assert_eq!(forgotten_rows, 1, "the forgotten row is in the bundle");
        let from_forgotten: Vec<(OwnerExportPinKind, Uuid)> = bundle
            .edges
            .iter()
            .filter(|edge| edge.source_t == derived)
            .map(|edge| (edge.kind, edge.target_t))
            .collect();
        assert!(
            from_forgotten.contains(&(OwnerExportPinKind::Origin, origin)),
            "the forgotten memory's origin pin is an edge: {from_forgotten:?}"
        );
        assert!(
            from_forgotten.contains(&(OwnerExportPinKind::Reference, referenced)),
            "the forgotten memory's ref pin is an edge: {from_forgotten:?}"
        );
        assert_eq!(bundle.count("edges"), bundle.edges.len());
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("forgotten pin edges failed");
}

/// The pins an exported memory or goal row declares, computed from the
/// streamed rows themselves: the oracle the projected pin lines must equal.
fn pins_declared_by_rows(
    memories: &[serde_json::Value],
    goals: &[serde_json::Value],
) -> Vec<OwnerExportPin> {
    let uuid = |value: &serde_json::Value| -> Option<Uuid> { value.as_str()?.parse().ok() };
    let mut pins = Vec::new();
    let mut push = |row: &serde_json::Value, column: &str, kind: OwnerExportPinKind| {
        let Some(source_t) = uuid(&row["t"]) else {
            return;
        };
        let targets: Vec<Uuid> = match &row[column] {
            serde_json::Value::Array(items) => items.iter().filter_map(uuid).collect(),
            scalar => uuid(scalar).into_iter().collect(),
        };
        for target_t in targets {
            pins.push(OwnerExportPin {
                source_t,
                target_t,
                kind,
            });
        }
    };
    for row in memories {
        push(row, "origins", OwnerExportPinKind::Origin);
        push(row, "refs", OwnerExportPinKind::Reference);
        push(row, "goal_refs", OwnerExportPinKind::Reference);
        push(row, "guided_by", OwnerExportPinKind::Reference);
        push(row, "reads", OwnerExportPinKind::Read);
        push(row, "forked_from", OwnerExportPinKind::Reference);
    }
    for row in goals {
        push(row, "motivated_by", OwnerExportPinKind::Reference);
    }
    pins
}

fn pin_order_key(pin: &OwnerExportPin) -> (String, String, &'static str) {
    (
        pin.source_t.to_string(),
        pin.target_t.to_string(),
        pin.kind.as_label(),
    )
}

/// A large owner streams as one header, every exportable surface's rows in
/// its declared key order or its empty marker, the deduplicated pins in
/// `(source_t, target_t, kind)` order — a forgotten memory's included — and
/// a trailer whose counts are the lines streamed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_large_owner_streams_every_surface_pin_and_count() {
    const FACTS: usize = 400;
    const ABSTRACTIONS: usize = 200;
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        let permit = OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact);
        let mut facts = Vec::with_capacity(FACTS);
        for i in 0..FACTS {
            let command = sketched(MemoryKind::Fact, &format!("fact number {i}"));
            facts.push(
                pg.ingest_fact_atomic(&permit, &command, None)
                    .await?
                    .memory_id
                    .into_inner(),
            );
        }
        let mut abstractions = Vec::with_capacity(ABSTRACTIONS);
        for i in 0..ABSTRACTIONS {
            // An origin also named as a reference is two pins of two kinds.
            let reference = facts[(i + 2) % FACTS];
            let origin = facts[i % FACTS];
            let command = draft(
                MemoryKind::Abstraction,
                vec![reference, reference, origin],
                vec![origin, facts[(i + 1) % FACTS]],
            );
            abstractions.push(
                pg.ingest_fact_atomic(&permit, &command, None)
                    .await?
                    .memory_id
                    .into_inner(),
            );
        }
        // Ingest keeps one copy per array, so a second field names the same
        // reference: a fork parent equal to the first ref. No write path
        // forks onto a referenced memory; a trigger-free update states it.
        let mut seed = pg.pool_for_tests().acquire().await?;
        sqlx::query("SET session_replication_role = replica")
            .execute(&mut *seed)
            .await?;
        // Raw UPDATE: the duplicate across fields is not reachable through a write path.
        let forked = sqlx::query(
            "UPDATE proxiima_core.memory SET forked_from = refs[1]
              WHERE t = ANY($1) AND cardinality(refs) > 0",
        )
        .bind(abstractions.iter().step_by(10).copied().collect::<Vec<_>>())
        .execute(&mut *seed)
        .await?
        .rows_affected();
        assert_eq!(forked, 20);
        sqlx::query("RESET session_replication_role")
            .execute(&mut *seed)
            .await?;
        drop(seed);
        let abstraction_permit = OwnerWritePermit::new_for_tests(owner, MemoryKind::Abstraction);
        for forgotten in abstractions.iter().step_by(20) {
            MemoryAuthoringPort::forget_memory(&pg, &abstraction_permit, MemoryId::new(*forgotten))
                .await?;
        }
        let perspective = proxiima_storage_pg::test_fixtures::TestDerived::perspective(
            MemoryId::new(abstractions[1]),
        )
        .create(&pg, owner)
        .await?
        .memory_id;
        TestGoal::new("large-owner-goal")
            .motivated_by(perspective)
            .create(&pg, owner)
            .await?;

        let surfaces = contract_sidecar_tables();
        let auth =
            ExportAuthorization::new_for_tests(OwnerExportTarget::PersonalOwner { user_id: user });
        let mut stream = Vec::new();
        let trailer = pg.export_owner(&auth, &surfaces, &mut stream).await?;
        let parsed = proxiima_storage_pg::test_fixtures::ParsedOwnerExport::parse(&stream)?;
        assert_eq!(
            parsed.trailer, trailer,
            "the returned trailer is the streamed one"
        );
        assert_eq!(parsed.owner(), owner);

        let lines: Vec<serde_json::Value> = stream
            .split_inclusive(|byte| *byte == b'\n')
            .map(serde_json::from_slice)
            .collect::<Result<_, _>>()?;
        assert_eq!(lines[0]["record"], "header");
        assert_eq!(lines[lines.len() - 1]["record"], "trailer");
        let empty_markers = lines
            .iter()
            .filter(|line| line["record"] == "empty_surface")
            .count();
        let row_lines = lines.iter().filter(|line| line["record"] == "row").count();
        let pin_lines = lines.iter().filter(|line| line["record"] == "pin").count();
        assert_eq!(lines.len(), 2 + row_lines + empty_markers + pin_lines);

        // Exactly the exportable surfaces, each once, empty ones marked.
        let expected: std::collections::BTreeSet<&str> = surfaces
            .surfaces()
            .iter()
            .filter(|surface| surface.export.carries_rows())
            .map(|surface| surface.table)
            .collect();
        let streamed: std::collections::BTreeSet<&str> =
            parsed.table_order.iter().map(String::as_str).collect();
        assert_eq!(streamed, expected);
        assert_eq!(parsed.table_order.len(), expected.len());
        let empty_tables = parsed
            .tables
            .values()
            .filter(|rows| rows.is_empty())
            .count();
        assert_eq!(empty_markers, empty_tables);
        assert!(
            empty_tables > 0,
            "a fresh store has surfaces this owner never wrote"
        );
        for (table, rows) in &parsed.tables {
            assert_eq!(parsed.count(table), rows.len(), "{table}");
        }

        // Rows in declared key order.
        let memory = parsed.table("proxiima_core.memory");
        assert_eq!(memory.len(), FACTS + ABSTRACTIONS + 1);
        assert_eq!(
            row_lines,
            parsed.tables.values().map(Vec::len).sum::<usize>()
        );
        let ts: Vec<Uuid> = memory
            .iter()
            .map(|row| row["t"].as_str().expect("t").parse())
            .collect::<Result<_, _>>()?;
        assert!(
            ts.windows(2).all(|pair| pair[0] < pair[1]),
            "memory rows follow t"
        );
        assert_eq!(
            memory
                .iter()
                .filter(|row| !row["forgotten_at"].is_null())
                .count(),
            ABSTRACTIONS.div_ceil(20)
        );
        assert!(parsed.count("proxiima_core.sketch") >= FACTS);

        // Pins: the deduplicated, ordered projection of the streamed rows.
        let mut declared = pins_declared_by_rows(memory, parsed.table("proxiima_core.goal"));
        let undeduplicated = declared.len();
        declared.sort_by(|left, right| pin_order_key(left).cmp(&pin_order_key(right)));
        declared.dedup();
        assert!(
            declared.len() < undeduplicated,
            "the fixture declares duplicate pins for the projection to collapse"
        );
        assert_eq!(parsed.edges, declared);
        assert!(
            parsed
                .edges
                .windows(2)
                .all(|pair| pin_order_key(&pair[0]) < pin_order_key(&pair[1])),
            "pins are strictly ordered, so none repeats"
        );
        assert_eq!(pin_lines, parsed.edges.len());
        assert_eq!(parsed.count("edges"), parsed.edges.len());
        let forgotten = abstractions[0];
        assert!(
            parsed
                .edges
                .iter()
                .any(|pin| pin.source_t == forgotten && pin.kind == OwnerExportPinKind::Origin),
            "a forgotten memory keeps its pins"
        );
        assert!(
            parsed
                .edges
                .iter()
                .any(|pin| pin.target_t == perspective.into_inner()),
            "the goal's motivation is a pin"
        );
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("large owner stream failed");
}

/// Accepts writes until `limit` bytes are taken, then fails every write.
struct FailingSink {
    taken: Vec<u8>,
    limit: usize,
}

impl tokio::io::AsyncWrite for FailingSink {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        if self.taken.len() + buf.len() > self.limit {
            return std::task::Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "the reader went away",
            )));
        }
        self.taken.extend_from_slice(buf);
        std::task::Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

/// A sink that fails mid-export fails the export, and what it took is a
/// stream without a trailer, which a reader refuses as cut.
#[tokio::test]
async fn a_sink_failing_mid_export_leaves_a_stream_without_a_trailer() {
    use proxiima_core::owner_inverse::OwnerImportRefusal;
    use proxiima_storage_pg::test_fixtures::ParsedOwnerExport;
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        let permit = OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact);
        for i in 0..20 {
            pg.ingest_fact_atomic(&permit, &sketched(MemoryKind::Fact, &format!("f{i}")), None)
                .await?;
        }
        let surfaces = contract_sidecar_tables();
        let auth =
            ExportAuthorization::new_for_tests(OwnerExportTarget::PersonalOwner { user_id: user });
        let mut whole = Vec::new();
        pg.export_owner(&auth, &surfaces, &mut whole).await?;
        assert!(ParsedOwnerExport::parse(&whole).is_ok());

        // Cut halfway, and one byte short of the trailer's last line.
        for limit in [whole.len() / 2, whole.len() - 1] {
            let mut sink = FailingSink {
                taken: Vec::new(),
                limit,
            };
            let error = pg
                .export_owner(&auth, &surfaces, &mut sink)
                .await
                .expect_err("a failing sink fails the export");
            assert!(
                matches!(&error, proxiima_core::StorageError::Internal(message)
                    if message.starts_with("owner export sink write failed")),
                "{error:?}"
            );
            assert!(
                whole.starts_with(&sink.taken),
                "the taken bytes are a prefix"
            );
            assert!(
                !sink
                    .taken
                    .split_inclusive(|byte| *byte == b'\n')
                    .any(|line| line.starts_with(br#"{"counts""#)),
                "no trailer before the cut"
            );
            assert_eq!(
                ParsedOwnerExport::parse(&sink.taken),
                Err(OwnerImportRefusal::NoTrailer)
            );
        }
        // The failed exports released their snapshot connections.
        pg.export_owner(&auth, &surfaces, &mut Vec::new()).await?;
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("cut stream detection failed");
}

/// Everything one export streams comes from one snapshot: a Fact, a Goal and
/// a pin committed for the same owner while the export is paused after its
/// header are wholly absent from it, and wholly present in the next one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn writes_committed_during_an_export_are_absent_from_it() {
    use proxiima_storage_pg::test_fixtures::{ParsedOwnerExport, TestDerived};
    use tokio::io::AsyncReadExt as _;
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = std::sync::Arc::new(PgStorage::connect_for_tests(url.clone()).await?);
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        let permit = OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact);
        let leaf = pg
            .ingest_fact_atomic(&permit, &sketched(MemoryKind::Fact, "before"), None)
            .await?
            .memory_id;
        let abstraction = TestDerived::abstraction(leaf)
            .create(&pg, owner)
            .await?
            .memory_id;
        let perspective = TestDerived::perspective(abstraction)
            .create(&pg, owner)
            .await?
            .memory_id;
        let surfaces = contract_sidecar_tables();
        let auth =
            ExportAuthorization::new_for_tests(OwnerExportTarget::PersonalOwner { user_id: user });

        // A pipe smaller than one line: the export blocks on its next
        // write until the reader reads on.
        let (mut writer, mut reader) = tokio::io::duplex(64);
        let export_pg = pg.clone();
        let export_surfaces = surfaces.clone();
        let export_auth =
            ExportAuthorization::new_for_tests(OwnerExportTarget::PersonalOwner { user_id: user });
        let paused = tokio::spawn(async move {
            let trailer = export_pg
                .export_owner(&export_auth, &export_surfaces, &mut writer)
                .await;
            drop(writer);
            trailer
        });
        let mut first = Vec::new();
        while !first.contains(&b'\n') {
            let mut byte = [0_u8; 1];
            reader.read_exact(&mut byte).await?;
            first.push(byte[0]);
        }
        assert!(
            first.starts_with(br#"{"derived_auth_path""#),
            "the header comes first"
        );
        assert!(!paused.is_finished(), "the export waits on its reader");

        // Another connection commits a Fact, a pin and a Goal for the owner.
        let fact = pg
            .ingest_fact_atomic(&permit, &sketched(MemoryKind::Fact, "during"), None)
            .await?
            .memory_id;
        let pinned = pg
            .ingest_fact_atomic(
                &permit,
                &draft(
                    MemoryKind::Abstraction,
                    vec![leaf.into_inner()],
                    vec![fact.into_inner()],
                ),
                None,
            )
            .await?
            .memory_id;
        let goal = TestGoal::new("during-export")
            .motivated_by(perspective)
            .create(&pg, owner)
            .await?;

        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).await?;
        let trailer = paused.await??;
        first.extend_from_slice(&rest);
        let during = ParsedOwnerExport::parse(&first)?;
        assert_eq!(during.trailer, trailer);

        let mentions = |parsed: &ParsedOwnerExport, id: Uuid| {
            let id = id.to_string();
            parsed
                .tables
                .values()
                .flatten()
                .any(|row| row.to_string().contains(&id))
                || parsed
                    .edges
                    .iter()
                    .any(|pin| pin.source_t.to_string() == id || pin.target_t.to_string() == id)
        };
        for id in [fact.into_inner(), pinned.into_inner(), goal.t, goal.handle] {
            assert!(
                !mentions(&during, id),
                "{id} was committed after the snapshot"
            );
        }
        assert_eq!(during.count("proxiima_core.memory"), 3);
        assert_eq!(during.count("proxiima_core.goal"), 0);
        assert_eq!(
            during.count("edges"),
            2,
            "abstraction→leaf, perspective→abstraction"
        );

        let after = export(&*pg, &auth, &surfaces).await?;
        for id in [fact.into_inner(), pinned.into_inner(), goal.t] {
            assert!(mentions(&after, id), "{id} is in the next export");
        }
        assert_eq!(after.count("proxiima_core.memory"), 5);
        assert_eq!(after.count("proxiima_core.goal"), 1);
        for pin in [
            OwnerExportPin {
                source_t: pinned.into_inner(),
                target_t: fact.into_inner(),
                kind: OwnerExportPinKind::Origin,
            },
            OwnerExportPin {
                source_t: pinned.into_inner(),
                target_t: leaf.into_inner(),
                kind: OwnerExportPinKind::Reference,
            },
            OwnerExportPin {
                source_t: goal.t,
                target_t: perspective.into_inner(),
                kind: OwnerExportPinKind::Reference,
            },
        ] {
            assert!(after.edges.contains(&pin), "{pin:?} is in the next export");
        }
        assert_eq!(after.count("edges"), during.count("edges") + 3);
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("single-snapshot export failed");
}

/// An export whose allowlist exposes exactly one pin column still executes
/// cleanly in Postgres and deduplicates repeated elements within that array.
#[tokio::test]
async fn a_single_pin_column_allowlist_executes_and_deduplicates_in_postgres() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        let permit = OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact);
        let target = pg
            .ingest_fact_atomic(&permit, &sketched(MemoryKind::Fact, "target"), None)
            .await?
            .memory_id
            .into_inner();
        let source = pg
            .ingest_fact_atomic(
                &permit,
                &draft(MemoryKind::Abstraction, vec![target], vec![target]),
                None,
            )
            .await?
            .memory_id
            .into_inner();

        // Inject a repeated element inside `refs` so the single-arm query
        // must deduplicate within one column, not only across `UNION` arms.
        let mut seed = pg.pool_for_tests().acquire().await?;
        sqlx::query("SET session_replication_role = replica")
            .execute(&mut *seed)
            .await?;
        sqlx::query("UPDATE proxiima_core.memory SET refs = ARRAY[$1, $1] WHERE t = $2")
            .bind(target)
            .bind(source)
            .execute(&mut *seed)
            .await?;
        sqlx::query("RESET session_replication_role")
            .execute(&mut *seed)
            .await?;
        drop(seed);

        let mut declared = contract_sidecar_tables().surfaces().to_vec();
        for surface in &mut declared {
            match surface.table {
                "proxiima_core.memory" => {
                    surface.export = proxiima_core::spiice::ExportRule::Allowlist(&["t", "refs"]);
                }
                "proxiima_core.goal" => {
                    surface.export = proxiima_core::spiice::ExportRule::Allowlist(&["t"]);
                }
                _ => {}
            }
        }
        let narrowed = OwnerSurfaces::from_surfaces(declared);
        let auth =
            ExportAuthorization::new_for_tests(OwnerExportTarget::PersonalOwner { user_id: user });
        let parsed = export(&pg, &auth, &narrowed).await?;
        assert_eq!(
            parsed.edges,
            vec![OwnerExportPin {
                source_t: source,
                target_t: target,
                kind: OwnerExportPinKind::Reference,
            }]
        );
        assert_eq!(parsed.count("edges"), 1);
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("single-arm pin projection failed");
}
