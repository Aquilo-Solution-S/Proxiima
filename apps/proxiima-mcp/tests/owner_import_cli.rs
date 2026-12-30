mod common;

use std::process::Output;
use std::sync::Arc;

use proxiima::{
    AuthzContext, Engine, GroupId, OwnerExportRecord, OwnerExportTarget, OwnerId,
    OwnerImportReceipt, OwnerRoles, UserId,
};
use proxiima_core::SpiiceRegistry;
use proxiima_pg_testkit::SplitRoleDb;
use proxiima_storage_pg::test_fixtures::{TestNote, create_user, fresh_pg};
use serde_json::json;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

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
    let (engine, witness) = Engine::new_with_system_authority_or_panic_for_tests(
        SpiiceRegistry::new().freeze_or_panic_for_tests(),
        Arc::new(source).storage_ports(),
    );
    let mut stream = Vec::new();
    let trailer = engine
        .export_owner(
            &AuthzContext::for_system(&witness, OwnerRoles::empty_for_subject(user)),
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
    let migrated = common::owner_import_command(&database, &store_number, "migrate").output()?;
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
        common::owner_import_command(&database, &store_number, "import")
            .arg(&archive)
            .output()
    };

    common::write_owner_archive(&archive, body)?;
    assert_refusal(&import()?, "the stream has no trailer");
    assert_eq!(imported_rows(&pool).await?, before);

    let future =
        proxiima_core::MemoryUuidGenerator::with_clock_offset_for_tests(time::Duration::days(365))
            .new_uuid(engine.store_number());
    let ahead = std::str::from_utf8(&stream)?.replace(
        &note.memory_id.into_inner().to_string(),
        &future.to_string(),
    );
    common::write_owner_archive(&archive, ahead.as_bytes())?;
    assert_refusal(&import()?, &future.to_string());
    assert_eq!(imported_rows(&pool).await?, before);

    let mut home_first = b"{\"record\":\"home\",\"name\":\"Ada\"}\n".to_vec();
    home_first.extend_from_slice(&stream);
    common::write_owner_archive(&archive, &home_first)?;
    assert_refusal(
        &import()?,
        "export.jsonl does not start with a readable engine export header",
    );
    assert_eq!(imported_rows(&pool).await?, before);

    for (table, cause) in [
        (
            "proxiima_core.blob_uploads",
            "holds a value of status this store cannot read",
        ),
        (
            "example_extension.note",
            "a surface this store does not carry",
        ),
    ] {
        let unsupported = with_surface_row(body, trailer.clone(), table, json!({}))?;
        common::write_owner_archive(&archive, &unsupported)?;
        let refused = import()?;
        assert_refusal(&refused, table);
        assert_refusal(&refused, cause);
        assert_eq!(imported_rows(&pool).await?, before);
    }

    common::write_owner_archive(&archive, &stream)?;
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

#[tokio::test]
async fn the_login_option_gives_the_space_to_whoever_signs_in_so() -> TestResult {
    const ISSUER: &str = "https://issuer.example";
    let (stream, exported, _, store_number) = local_archive(None).await?;
    let store_number = store_number.to_string();
    let database = SplitRoleDb::create("owner_import_cli_given", &[]).await?;
    let migrated = common::owner_import_command(&database, &store_number, "migrate").status()?;
    assert!(migrated.success());
    let files = tempfile::tempdir()?;
    let archive = files.path().join("export.zip");
    common::write_owner_archive(&archive, &stream)?;
    let import = || {
        let mut import = common::owner_import_command(&database, &store_number, "import");
        import.arg(&archive).args(["--login", "subject-1"]);
        import
    };
    assert_refusal(
        &import().env_remove("PROXIIMA_OIDC_ISSUER").output()?,
        "a login needs PROXIIMA_OIDC_ISSUER",
    );
    // An issuer no server starts with would give the space to nobody.
    assert_refusal(
        &import()
            .env("PROXIIMA_OIDC_ISSUER", "issuer.example")
            .output()?,
        "issuer",
    );
    let imported = import().env("PROXIIMA_OIDC_ISSUER", ISSUER).output()?;
    assert!(
        imported.status.success(),
        "{}",
        String::from_utf8_lossy(&imported.stderr)
    );
    let person = OwnerId::from(UserId::of_login(ISSUER, "subject-1"));
    let receipt: OwnerImportReceipt = serde_json::from_slice(&imported.stdout)?;
    assert_eq!(receipt.owner, person);
    let rows = imported_rows(&sqlx::PgPool::connect(&database.admin_url()).await?).await?;
    assert!(rows.contains(&person.to_string()));
    assert!(!rows.contains(&exported.to_string()));
    Ok(())
}

/// Only a person's space goes to a login, and that is said before the command
/// asks for an object store, which this archive needs, or for a database.
#[tokio::test]
async fn a_groups_archive_goes_to_no_login() -> TestResult {
    let (stream, _, _, store_number) = local_archive(None).await?;
    let stream = naming_a_file(&stream)?;
    let group = GroupId::new(Uuid::now_v7());
    let mut records: Vec<OwnerExportRecord> = stream
        .split_inclusive(|&byte| byte == b'\n')
        .map(serde_json::from_slice)
        .collect::<Result<_, _>>()?;
    let OwnerExportRecord::Header(header) = &mut records[0] else {
        return Err("a stream starts with its header".into());
    };
    header.owner = OwnerId::from(group);
    header.target = OwnerExportTarget::GroupOwner { group_id: group };
    let mut stream = Vec::new();
    for record in records {
        stream.extend(record.to_jsonl_line()?);
    }
    let files = tempfile::tempdir()?;
    let archive = files.path().join("export.zip");
    common::write_owner_archive(&archive, &stream)?;
    let nowhere = "postgres://proxiima@127.0.0.1:1/none";
    for recipient in [&["--local"][..], &["--login", "subject-1"][..]] {
        let refused = std::process::Command::new(env!("CARGO_BIN_EXE_proxiima-mcp"))
            .env_clear()
            .arg("import")
            .arg(&archive)
            .args(recipient)
            .envs([
                ("DATABASE_URL", nowhere),
                ("PROXIIMA_PLATFORM_DATABASE_URL", nowhere),
                ("PROXIIMA_STORE_NUMBER", &store_number.to_string()),
                ("PROXIIMA_OIDC_ISSUER", "https://issuer.example"),
            ])
            .output()?;
        assert_refusal(
            &refused,
            &format!(
                "the stream is of the group {group}",
                group = OwnerId::from(group)
            ),
        );
    }
    Ok(())
}

#[tokio::test]
async fn an_archive_naming_files_without_an_object_store_reaches_no_database() -> TestResult {
    let (stream, _, _, store_number) = local_archive(None).await?;
    let names_a_file = naming_a_file(&stream)?;
    let files = tempfile::tempdir()?;
    let archive = files.path().join("export.zip");
    common::write_owner_archive(&archive, &names_a_file)?;
    // No database answers here: the refusal comes before any is reached.
    let nowhere = "postgres://proxiima@127.0.0.1:1/none";
    let refused = std::process::Command::new(env!("CARGO_BIN_EXE_proxiima-mcp"))
        .env_clear()
        .arg("import")
        .arg(&archive)
        .envs([
            ("DATABASE_URL", nowhere),
            ("PROXIIMA_PLATFORM_DATABASE_URL", nowhere),
            ("PROXIIMA_STORE_NUMBER", &store_number.to_string()),
        ])
        .output()?;
    assert_refusal(
        &refused,
        "the archive carries files; set the PROXIIMA_S3_* block",
    );
    Ok(())
}

#[tokio::test]
async fn local_import_bootstraps_and_only_accepts_a_repeat_for_the_same_owner() -> TestResult {
    let (stream, owner, handle, store_number) = local_archive(None).await?;
    let (other_stream, other_owner, _, other_store_number) = local_archive(Some(handle)).await?;
    assert_ne!(other_owner, owner);
    assert_eq!(other_store_number, store_number);

    let database = SplitRoleDb::create("local_archive_destination", &[]).await?;
    let files = tempfile::tempdir()?;
    let archive = files.path().join("export.zip");
    let import = || {
        common::owner_import_command(&database, "", "import")
            .env_remove("PROXIIMA_STORE_NUMBER")
            .arg("--local")
            .arg(&archive)
            .output()
    };
    common::write_owner_archive(&archive, &stream)?;
    let first = import()?;
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    // The local issuer signs the opener in as the login the command reports.
    let login = |already_imported: bool| {
        json!({"issuer": "http://localhost/open-export", "subject": owner,
               "store_number": store_number, "already_imported": already_imported})
    };
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&first.stdout)?,
        login(false)
    );
    let pool = sqlx::PgPool::connect(&database.admin_url()).await?;
    let after = imported_rows(&pool).await?;
    let opener = UserId::of_login("http://localhost/open-export", &owner.to_string());
    assert!(after.contains(&OwnerId::from(opener).to_string()));
    assert!(!after.contains(&owner.to_string()));

    let repeat = import()?;
    assert!(
        repeat.status.success(),
        "{}",
        String::from_utf8_lossy(&repeat.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&repeat.stdout)?,
        login(true)
    );
    assert_eq!(imported_rows(&pool).await?, after);

    common::write_owner_archive(&archive, &other_stream)?;
    assert_refusal(
        &import()?,
        &format!("this store already holds the series {handle}"),
    );
    assert_eq!(imported_rows(&pool).await?, after);
    Ok(())
}

async fn local_archive(handle: Option<Uuid>) -> TestResult<(Vec<u8>, OwnerId, Uuid, u16)> {
    let (source, _source_db) = fresh_pg("local_archive_source").await;
    let user = UserId::new(Uuid::now_v7());
    let owner = OwnerId::from(user);
    create_user(source.pool_for_tests(), user).await?;
    let note = TestNote::new("garden", "sow beans after the frost");
    let note = match handle {
        Some(handle) => note.handle(handle),
        None => note,
    };
    let written = note.create(&source, owner).await?;
    let (engine, witness) = Engine::new_with_system_authority_or_panic_for_tests(
        SpiiceRegistry::new().freeze_or_panic_for_tests(),
        Arc::new(source).storage_ports(),
    );
    let mut stream = Vec::new();
    engine
        .export_owner(
            &AuthzContext::for_system(&witness, OwnerRoles::empty_for_subject(user)),
            OwnerExportTarget::PersonalOwner { user_id: user },
            &mut stream,
        )
        .await?;
    Ok((stream, owner, written.handle, engine.store_number()))
}

/// `stream` with a completed upload receipt, which names a file.
fn naming_a_file(stream: &[u8]) -> TestResult<Vec<u8>> {
    // The trailer is the last line.
    let cut = stream[..stream.len() - 1]
        .iter()
        .rposition(|&byte| byte == b'\n')
        .ok_or("a trailer line")?;
    let (body, trailer) = stream.split_at(cut + 1);
    let OwnerExportRecord::Trailer(trailer) = serde_json::from_slice(trailer)? else {
        return Err("the last line is the trailer".into());
    };
    with_surface_row(
        body,
        trailer,
        "proxiima_core.blob_uploads",
        json!({ "status": "completed" }),
    )
}

/// The stream `body` with `row` as the one row of `table`.
fn with_surface_row(
    body: &[u8],
    mut trailer: proxiima::OwnerExportTrailer,
    table: &str,
    row: serde_json::Value,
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
        row,
    });
    trailer.counts.insert(table.to_owned(), 1);
    records.push(OwnerExportRecord::Trailer(trailer));
    let mut stream = Vec::new();
    for record in records {
        stream.extend(record.to_jsonl_line()?);
    }
    Ok(stream)
}
