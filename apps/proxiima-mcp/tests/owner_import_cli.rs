use std::io::Write;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::Arc;

use proxiima::{
    AuthPath, AuthzContext, Engine, OWNER_EXPORT_ENTRY, OwnerExportRecord, OwnerExportTarget,
    OwnerId, OwnerImportReceipt, UserId,
};
use proxiima_core::SpiiceRegistry;
use proxiima_pg_testkit::SplitRoleDb;
use proxiima_storage_pg::test_fixtures::{TestNote, create_user, fresh_pg};
use serde_json::json;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn command(database: &SplitRoleDb, store_number: &str, verb: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_proxiima-mcp"));
    command.env_clear().arg(verb).envs([
        ("DATABASE_URL", database.runtime_url()),
        ("PROXIIMA_PLATFORM_DATABASE_URL", database.platform_url()),
        ("PROXIIMA_STORE_NUMBER", store_number),
    ]);
    command
}

fn write_archive(path: &Path, stream: &[u8]) -> TestResult {
    let mut archive = zip::ZipWriter::new(std::fs::File::create(path)?);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .large_file(true);
    archive.start_file(OWNER_EXPORT_ENTRY, options)?;
    archive.write_all(stream)?;
    archive.start_file("home.json", options)?;
    archive.write_all(b"{}")?;
    archive.finish()?;
    Ok(())
}

fn assert_refusal(output: &Output, cause: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains(cause), "{stderr}");
    assert!(output.stdout.is_empty(), "a refusal prints no receipt");
}

async fn imported_rows(pool: &sqlx::PgPool) -> Result<String, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT jsonb_build_array(
            (SELECT jsonb_agg(to_jsonb(m) ORDER BY m.t) FROM proxiima_core.memory m),
            (SELECT jsonb_agg(to_jsonb(h) ORDER BY h.handle) FROM proxiima_core.memory_head h),
            (SELECT jsonb_agg(to_jsonb(o) ORDER BY to_jsonb(o)) FROM proxiima_core.owners o)
        )::text",
    )
    .fetch_one(pool)
    .await
}

#[tokio::test]
async fn imports_a_core_archive_and_leaves_prior_rows_intact_on_refusal() -> TestResult {
    let (source, _source_db) = fresh_pg("owner_import_cli_source").await;
    let user = UserId::new(Uuid::now_v7());
    let owner = OwnerId::from(user);
    create_user(source.pool_for_tests(), user).await?;
    let note = TestNote::new("garden", "sow beans after the frost")
        .create(&source, owner)
        .await?;
    let engine = Engine::new_or_panic_for_tests(
        SpiiceRegistry::new().freeze_or_panic_for_tests(),
        Arc::new(source).storage_ports(),
    );
    let mut stream = Vec::new();
    let trailer = engine
        .export_owner(
            &AuthzContext::for_subject(user, AuthPath::System),
            OwnerExportTarget::PersonalOwner { user_id: user },
            &mut stream,
        )
        .await?;
    let trailer_line = OwnerExportRecord::Trailer(trailer.clone()).to_jsonl_line()?;
    let body = stream
        .strip_suffix(trailer_line.as_slice())
        .ok_or("export trailer")?;

    let store_number = engine.store_number().to_string();
    let database = SplitRoleDb::create("owner_import_cli_destination", &[]).await?;
    let migrated = command(&database, &store_number, "migrate").output()?;
    assert!(
        migrated.status.success(),
        "{}",
        String::from_utf8_lossy(&migrated.stderr)
    );
    let pool = sqlx::PgPool::connect(&database.admin_url()).await?;
    let before = imported_rows(&pool).await?;

    let files = tempfile::tempdir()?;
    let archive = files.path().join("export.zip");
    let import = || {
        command(&database, &store_number, "import")
            .arg(&archive)
            .output()
    };

    write_archive(&archive, body)?;
    assert_refusal(&import()?, "the stream has no trailer");
    assert_eq!(imported_rows(&pool).await?, before);

    for (table, cause) in [
        ("proxiima_core.blob_uploads", "which an import refuses"),
        (
            "example_extension.note",
            "a surface this store does not carry",
        ),
    ] {
        let unsupported = with_unsupported_surface(body, trailer.clone(), table)?;
        write_archive(&archive, &unsupported)?;
        let refused = import()?;
        assert_refusal(&refused, table);
        assert_refusal(&refused, cause);
        assert_eq!(imported_rows(&pool).await?, before);
    }

    write_archive(&archive, &stream)?;
    let imported = import()?;
    assert!(
        imported.status.success(),
        "{}",
        String::from_utf8_lossy(&imported.stderr)
    );
    let receipt: OwnerImportReceipt = serde_json::from_slice(&imported.stdout)?;
    assert_eq!(receipt.owner, owner);
    assert_eq!(receipt.written.get("proxiima_core.memory"), Some(&1));
    let after = imported_rows(&pool).await?;
    assert!(after.contains(&note.memory_id.into_inner().to_string()));
    assert_refusal(
        &import()?,
        &format!("this store already holds the series {}", note.handle),
    );
    assert_eq!(imported_rows(&pool).await?, after);
    Ok(())
}

fn with_unsupported_surface(
    body: &[u8],
    mut trailer: proxiima::OwnerExportTrailer,
    table: &str,
) -> TestResult<Vec<u8>> {
    let mut records: Vec<OwnerExportRecord> = body
        .split_inclusive(|&byte| byte == b'\n')
        .map(serde_json::from_slice)
        .collect::<Result<_, _>>()?;
    records.retain(|record| {
        !matches!(record, OwnerExportRecord::EmptySurface { table: name } if name == table)
    });
    records.push(OwnerExportRecord::Row {
        table: table.to_owned(),
        row: json!({}),
    });
    trailer.counts.insert(table.to_owned(), 1);
    records.push(OwnerExportRecord::Trailer(trailer));
    let mut stream = Vec::new();
    for record in records {
        stream.extend(record.to_jsonl_line()?);
    }
    Ok(stream)
}
