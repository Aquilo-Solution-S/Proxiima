// Each integration-test binary independently includes this module via
// `mod common;`. Items unused by a particular binary would otherwise trip
// `dead_code` even though another binary uses them.
#![allow(dead_code)]

pub async fn split_roles(admin_url: &str) -> Result<(String, String), sqlx::Error> {
    let options = admin_url.parse::<sqlx::postgres::PgConnectOptions>()?;
    proxiima_pg_testkit::split_role_urls(options.get_database().expect("fixture database")).await
}

pub fn schemas() -> &'static [&'static str] {
    &["proxiima_core"]
}

pub async fn runtime_storage(
    runtime_url: &str,
    platform_url: &str,
) -> Result<proxiima_storage_pg::PgStorage, Box<dyn std::error::Error>> {
    let migration = proxiima_storage_pg::PgMigrationStorage::connect_with_config(
        platform_url,
        proxiima_storage_pg::PgPoolConfig::from_env()?,
        proxiima_storage_pg::PgTuning::from_env()?,
    )
    .await?;
    migration.run_migrations().await?;
    migration.initialize_store_number(0).await?;
    let scope = proxiima_storage_pg::PgPlatformScope::new(
        sqlx::PgPool::connect(platform_url).await?,
        schemas(),
    )
    .await?;
    Ok(proxiima_storage_pg::PgStorage::connect_with_config(
        runtime_url,
        proxiima_storage_pg::PgPoolConfig::from_env()?,
        proxiima_storage_pg::PgTuning::from_env()?,
        scope,
        0,
    )
    .await?)
}

pub async fn owner_access(
    runtime_url: &str,
    platform_url: &str,
) -> Result<proxiima_storage_pg::PgOwnerAccessResolver, Box<dyn std::error::Error>> {
    let migration = proxiima_storage_pg::PgMigrationStorage::connect_with_config(
        platform_url,
        proxiima_storage_pg::PgPoolConfig::from_env()?,
        proxiima_storage_pg::PgTuning::from_env()?,
    )
    .await?;
    migration.run_migrations().await?;
    migration.initialize_store_number(0).await?;
    migrated_owner_access(runtime_url, platform_url).await
}

pub async fn migrated_owner_access(
    runtime_url: &str,
    platform_url: &str,
) -> Result<proxiima_storage_pg::PgOwnerAccessResolver, Box<dyn std::error::Error>> {
    let scope = proxiima_storage_pg::PgPlatformScope::new(
        sqlx::PgPool::connect(platform_url).await?,
        schemas(),
    )
    .await?;
    Ok(proxiima_storage_pg::PgOwnerAccessResolver::new(
        sqlx::PgPool::connect(runtime_url).await?,
        scope,
    ))
}

use std::io::Write as _;
use std::path::Path;
use std::process::Command;

pub fn owner_import_command(
    database: &proxiima_pg_testkit::SplitRoleDb,
    store_number: &str,
    verb: &str,
) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_proxiima-mcp"));
    command.env_clear().arg(verb).envs([
        ("DATABASE_URL", database.runtime_url()),
        ("PROXIIMA_PLATFORM_DATABASE_URL", database.platform_url()),
        ("PROXIIMA_STORE_NUMBER", store_number),
    ]);
    command
}

pub fn write_owner_archive(path: &Path, stream: &[u8]) -> Result<(), Box<dyn std::error::Error>> {
    let mut archive = zip::ZipWriter::new(std::fs::File::create(path)?);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .large_file(true);
    archive.start_file(proxiima::OWNER_EXPORT_ENTRY, options)?;
    archive.write_all(stream)?;
    archive.start_file("home.json", options)?;
    archive.write_all(b"{}")?;
    archive.finish()?;
    Ok(())
}
