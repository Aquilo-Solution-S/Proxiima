use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::path::PathBuf;

use proxiima::UnnamedObjects;

pub const DEFAULT_BIND: &str = proxiima_core::ledger!(Proxiima.Transport.canonicalBind);
pub const DEFAULT_DATABASE_URL: &str =
    proxiima_core::ledger!(Proxiima.Repository.mcpDefaultDatabaseUrl);

/// Rows per transaction of `maintain-storage` without `--batch-size`.
const DEFAULT_MAINTENANCE_BATCH: NonZeroU32 = NonZeroU32::new(proxiima_core::ledger!(
    Proxiima.ObjectMaintenance.cliBatchDefault
))
.unwrap();

/// `DATABASE_URL`, or the dev default when it is not configured.
fn database_url_from_env() -> String {
    proxiima::settings::DATABASE_URL
        .read_source(&proxiima_core::ProcessEnv)
        .unwrap_or_else(|| DEFAULT_DATABASE_URL.to_string())
}

/// Usage and the settings under `Proxiima.Configuration.documentationSources`.
#[must_use]
pub fn usage() -> String {
    format!(
        "{USAGE}\nEnvironment:\n{}",
        proxiima::settings::plain_text(proxiima::settings::all().chain(crate::settings::SETTINGS))
    )
}

const USAGE: &str = "\
Usage:
  proxiima-mcp [serve] [OPTIONS]
  proxiima-mcp migrate [OPTIONS]
  proxiima-mcp import <ARCHIVE> [OPTIONS]
  proxiima-mcp maintain-embeddings [OPTIONS]
  proxiima-mcp maintain-storage [OPTIONS]
  proxiima-mcp maintain-blobs [OPTIONS]

Proxiima Streamable HTTP MCP server. It validates the database schema and
refuses one that `migrate` has not brought to this release.

Auth:
  (OIDC)                   Set PROXIIMA_OIDC_ISSUER + PROXIIMA_OIDC_AUDIENCE
                           (see Environment) for bearer-JWT auth.

Optional:
  --database-url <URL>     Postgres URL (defaults to DATABASE_URL or proxiima_dev)
  --bind <ADDR:PORT>       Bind address override (loopback only)
  -h, --help               Print this message

Migration:
  migrate                  Apply pending migrations, initialize the store
                           number and, with PROXIIMA_RUNTIME_GRANTS, grant
                           the runtime role. Run it before starting or
                           replacing servers

Maintenance:
  maintain-embeddings      One self-healing pass: orphan sweep, reconcile
                           enqueue, health report.
                           Cron-safe (skips if another pass holds the lease)
  maintain-storage         One storage pass: sweep expired uploads and/or
                           retry object-store purge debt. Cron-safe
  maintain-blobs           One reconcile pass over the S3 bucket: report
                           artefacts whose object is gone, objects no row
                           claims, and rows naming another store. Deletes
                           and repairs nothing directly; owes a canonical
                           object only an aborted or expired upload implies,
                           and with --sweep-unnamed-objects an old one no
                           row names

Endpoint:
  http://127.0.0.1:31415/mcp
  An ordinary person's OIDC sign-in without an `owner` claim defaults to
  their personal space. To start in another authorized space, or with a
  token that carries one, include X-Proxiima-Owner: <uuid> with the owner's
  bare UUID. The server binds the selected owner to Mcp-Session-Id.

Tools:
  The MCP tools/list call returns the tools this server serves the caller.
";

pub const MIGRATE_USAGE: &str = "\
Usage: proxiima-mcp migrate [OPTIONS]

Bring the database to this release: apply every pending core migration under
PROXIIMA_MISSING_MIGRATION_POLICY, initialize PROXIIMA_STORE_NUMBER, and, with
PROXIIMA_RUNTIME_GRANTS=true, grant the runtime role (DATABASE_URL) its
privileges. Runs on PROXIIMA_MIGRATION_DATABASE_URL, else on
PROXIIMA_PLATFORM_DATABASE_URL, which must reach Postgres directly or through
a session-mode pool. Serving and the maintain-* commands only validate the
schema and refuse a database this step has not brought current.

Optional:
  --database-url <URL>     Runtime Postgres URL (defaults to DATABASE_URL or proxiima_dev)
  -h, --help               Print this message
";

pub(crate) const IMPORT_USAGE: &str = "\
Usage: proxiima-mcp import <ARCHIVE> [OPTIONS]

Import an owner export ZIP into a migrated database and print its JSON receipt.
Exit status 2 means the import committed and the receipt could not be written.

Optional:
  --login <SUB>            Import a person's space for whoever signs in as this
                           login at PROXIIMA_OIDC_ISSUER, instead of for the
                           owner the archive names. A person who signs in with
                           another issuer or login has another ID
  --local                  Prepare a store on this machine, import a person's
                           space for its local login and report that login and
                           the store number
  --database-url <URL>     Postgres URL (defaults to DATABASE_URL or proxiima_dev)
  -h, --help               Print this message
";

pub(crate) struct ImportConfig {
    pub archive: PathBuf,
    pub database_url: String,
    pub recipient: Recipient,
}

/// Who gets the space an archive holds.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Recipient {
    /// The owner the archive names.
    Exported,
    /// The person this login at `PROXIIMA_OIDC_ISSUER` is.
    Login(String),
    /// The login the opener of a local store signs in with.
    LocalLogin,
}

pub const MAINTAIN_USAGE: &str = "\
Usage: proxiima-mcp maintain-embeddings [OPTIONS]

One embedding self-healing pass, in order: sweep orphaned embedding rows,
enqueue jobs for memories and Goals that need the target space (either each
Owner's configured route from PROXIIMA_EMBED_ROUTER_URL, or the single model at
PROXIIMA_EMBED_DIM, default 1024), then print a health report (backlog,
orphans, recall canary). The serving process drains the queue.
Passes are serialized by a maintenance lease in Postgres; when another pass
holds it, this run prints a skip notice and exits 0 — safe to fire from cron.

Optional:
  --database-url <URL>     Postgres URL (defaults to DATABASE_URL or proxiima_dev)
  --model <ID>             Embedding model id (defaults to PROXIIMA_EMBED_MODEL; omit when PROXIIMA_EMBED_ROUTER_URL is set)
  --missing-only           Enqueue memories and Goals with no embedding in the target space (default)
  --include-stale          Also re-enqueue those that have one
  --since <RFC3339>        Only scan memories and Goals created at/after the timestamp
  --limit <N>              Maximum memories and Goals to enqueue (omit for the full graph)
  -h, --help               Print this message
";

pub const MAINTAIN_BLOBS_USAGE: &str = "\
Usage: proxiima-mcp maintain-blobs [OPTIONS]

One reconcile pass over the configured S3 bucket and the rows that name it.
It deletes nothing and repairs nothing directly, because the direction that
matters cannot be repaired from here — the bytes are gone, and only a bucket
version or a backup still has them. One exception: it records purge debt for
a canonical object only an aborted or expired upload implies (counted as
newly-owed), and the drain removes it.

With --sweep-unnamed-objects it also owes a canonical object that no row and
no purge debt names once it is older than a day (an owner import's lease).
After restoring PostgreSQL alone, that deletes every object uploaded since
the restored point: restore the object store to the same point first.

Reports three separate numbers, which are three different problems:
  missing   an artefact the corpus claims to hold whose object is absent.
            A CITATION THAT CANNOT BE RESOLVED. This is the one to alert on
  orphans   objects no row claims and no purge debt owes: cost and
            retention, nothing broken
  owed      objects with purge debt: the drain removes them
  newly-owed
            canonical objects only an aborted or expired upload implies,
            put after it ended, and with --sweep-unnamed-objects the old
            ones no row names: owed now, so the drain removes them
  stale-transfers
            pending/ transfer keys no in-flight upload claims
  foreign   rows naming another bucket, or any key other than the one
            derived from the row's own upload id. Neither loss nor waste -
            a hand-written locator, not something this host minted

Requires the same PROXIIMA_S3_* block the host runs with; the bucket is taken
from the environment rather than a flag so it cannot be pointed at a store
the database has no relation to.

Optional:
  --database-url <URL>     Postgres URL (defaults to DATABASE_URL or proxiima_dev)
  --sweep-unnamed-objects  Also owe old canonical objects no row names
  -h, --help               Print this help
";

// The action declarations generate both flag recognition and static help.
macro_rules! storage_actions {
    ($header:literal; $($action:ident = $flag:literal => $help:literal),+ $(,)?; $($options:expr),+ $(,)?) => {
        enum StorageAction { $($action),+ }

        impl StorageAction {
            fn parse(flag: &str) -> Option<Self> {
                match flag {
                    $($flag => Some(Self::$action),)+
                    _ => None,
                }
            }

            const fn flag(self) -> &'static str {
                match self {
                    $(Self::$action => $flag,)+
                }
            }
        }

        pub const STORAGE_MAINTENANCE_USAGE: &str =
            concat!($header, $("  ", $flag, $help, "\n",)+ $($options),+);
    };
}

storage_actions! {
    "\
Usage: proxiima-mcp maintain-storage [OPTIONS]

One storage-maintenance pass. Passes are serialized by a maintenance lease in
Postgres; when another pass holds it, this run prints a skip notice and exits
0 — safe to fire from cron. A Proxiima server with an object store runs the
same sweep and drain in-process under the same lease
(PROXIIMA_OBJECT_PURGE_INTERVAL_SECS); this command is for a host that runs
no server, to name stuck debt, or to name and drain debt owed to another
store, which a server refuses to start over.

Neither action is a promise to a user. The sweep records purge debt for
expired uploads. The drain finishes destruction a committed owner erase
already owes the object store. What a host promises about retention or
holds is the host's to enforce before it calls erase.

At least one action flag is required — there are deliberately no
destruction defaults.

Actions (at least one):
";
    Retry = "--retry-cold-object-purges" => "
                           Retry a bounded batch of exact object-store keys
                           left by committed owner erases. Live retry
                           requires the serving host's PROXIIMA_S3_* block.
                           Exits non-zero while debt is owed to another
                           object store",
    Sweep = "--sweep-expired-uploads" => "  Expire uploads whose TTL passed before they were
                           staged, owing both of their keys. Requires the
                           PROXIIMA_S3_* block; not with --dry-run";
    "
Optional:
  --database-url <URL>     Postgres URL (defaults to DATABASE_URL or proxiima_dev)
  --batch-size <N>         Rows per transaction (default ",
    proxiima_core::ledger!(Proxiima.ObjectMaintenance.cliBatchDefault),
    ")
  --dry-run                Report what would be purged without
                           changing anything
  -h, --help               Print this message
",
}

#[derive(Clone)]
pub struct McpConfig {
    pub database_url: String,
    pub bind: Option<SocketAddr>,
}

impl std::fmt::Debug for McpConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpConfig")
            .field("database_url", &"<redacted>")
            .field("bind", &self.bind)
            .finish()
    }
}

/// What `migrate` needs: the runtime URL, which the runtime-grant plan
/// names. The schema is migrated on the platform or migration URL.
pub struct MigrateConfig {
    pub database_url: String,
}

impl std::fmt::Debug for MigrateConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MigrateConfig")
            .field("database_url", &"<redacted>")
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct MaintainConfig {
    pub database_url: String,
    pub model: Option<String>,
    pub scope: ReconcileScope,
    pub limit: Option<i64>,
}

impl std::fmt::Debug for MaintainConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MaintainConfig")
            .field("database_url", &"<redacted>")
            .field("model", &self.model)
            .field("scope", &self.scope)
            .field("limit", &self.limit)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconcileScope {
    MissingOnly,
    IncludeStale,
    Since(time::OffsetDateTime),
}

#[derive(Clone, PartialEq, Eq)]
pub struct StorageMaintenanceConfig {
    pub database_url: String,
    pub retry_cold_object_purges: bool,
    pub sweep_expired_uploads: bool,
    pub batch_size: NonZeroU32,
    pub dry_run: bool,
}

impl std::fmt::Debug for StorageMaintenanceConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorageMaintenanceConfig")
            .field("database_url", &"<redacted>")
            .field("retry_cold_object_purges", &self.retry_cold_object_purges)
            .field("sweep_expired_uploads", &self.sweep_expired_uploads)
            .field("batch_size", &self.batch_size)
            .field("dry_run", &self.dry_run)
            .finish()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ArgsError {
    #[error("help requested")]
    Help,
    #[error("{0}")]
    Invalid(String),
}

impl ArgsError {
    #[must_use]
    pub fn is_help(&self) -> bool {
        matches!(self, Self::Help)
    }
}

/// The arguments of one subcommand, read flag by flag. Every parser asks first which flag it
/// has, and only a flag that takes a value then reads one, so an unknown flag is always
/// reported as unknown and a value is never the next flag.
struct Flags<I> {
    rest: I,
}

impl<I: Iterator<Item = String>> Flags<I> {
    fn new(args: impl IntoIterator<IntoIter = I>) -> Self {
        Self {
            rest: args.into_iter(),
        }
    }

    /// The next flag; `-h` and `--help` end the parse as [`ArgsError::Help`].
    fn next_flag(&mut self) -> Result<Option<String>, ArgsError> {
        match self.rest.next() {
            Some(flag) if matches!(flag.as_str(), "-h" | "--help") => Err(ArgsError::Help),
            flag => Ok(flag),
        }
    }

    /// The value of `flag`: the next argument, which must not itself be a flag.
    fn value(&mut self, flag: &str) -> Result<String, ArgsError> {
        self.rest
            .next()
            .filter(|value| !value.starts_with("--"))
            .ok_or_else(|| ArgsError::Invalid(format!("flag {flag} expects a value")))
    }
}

fn unknown_flag(flag: &str) -> ArgsError {
    ArgsError::Invalid(format!("unknown flag: {flag}"))
}

/// # Errors
///
/// Returns `ArgsError` for help, unknown flags, missing values, or unreadable
/// current dir.
pub fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<McpConfig, ArgsError> {
    let mut database_url: Option<String> = None;
    let mut bind: Option<SocketAddr> = None;

    let mut flags = Flags::new(args);
    while let Some(flag) = flags.next_flag()? {
        match flag.as_str() {
            "--database-url" => database_url = Some(flags.value("--database-url")?),
            "--bind" => {
                let value = flags.value("--bind")?;
                let parsed: SocketAddr = value.parse().map_err(|err| {
                    ArgsError::Invalid(format!("invalid --bind {value:?}: {err}"))
                })?;
                if !parsed.ip().is_loopback() {
                    return Err(ArgsError::Invalid(format!(
                        "--bind must be loopback, got {}",
                        parsed.ip()
                    )));
                }
                bind = Some(parsed);
            }
            other => return Err(unknown_flag(other)),
        }
    }

    let database_url = database_url.unwrap_or_else(database_url_from_env);

    Ok(McpConfig { database_url, bind })
}

/// # Errors
///
/// Returns `ArgsError` for help, unknown flags, or a missing value.
pub fn parse_migrate_args<I: IntoIterator<Item = String>>(
    args: I,
) -> Result<MigrateConfig, ArgsError> {
    let mut database_url: Option<String> = None;
    let mut flags = Flags::new(args);
    while let Some(flag) = flags.next_flag()? {
        match flag.as_str() {
            "--database-url" => database_url = Some(flags.value("--database-url")?),
            other => return Err(unknown_flag(other)),
        }
    }
    let database_url = database_url.unwrap_or_else(database_url_from_env);
    Ok(MigrateConfig { database_url })
}

pub(crate) fn parse_import_args(
    args: impl IntoIterator<Item = String>,
) -> Result<ImportConfig, ArgsError> {
    let mut archive = None;
    let mut database_url = None;
    let mut recipient = Recipient::Exported;
    let mut flags = Flags::new(args);
    while let Some(arg) = flags.next_flag()? {
        match arg.as_str() {
            flag @ ("--local" | "--login") => {
                if recipient != Recipient::Exported {
                    return Err(ArgsError::Invalid(
                        "import takes one of --local and --login, once".into(),
                    ));
                }
                recipient = match flag {
                    "--login" => Recipient::Login(flags.value("--login")?),
                    _ => Recipient::LocalLogin,
                };
            }
            "--database-url" => database_url = Some(flags.value("--database-url")?),
            other if other.starts_with('-') => return Err(unknown_flag(other)),
            _ if archive.is_some() => {
                return Err(ArgsError::Invalid("import takes one archive path".into()));
            }
            _ => archive = Some(PathBuf::from(arg)),
        }
    }
    Ok(ImportConfig {
        archive: archive
            .ok_or_else(|| ArgsError::Invalid("import requires an archive path".into()))?,
        database_url: database_url.unwrap_or_else(database_url_from_env),
        recipient,
    })
}

/// # Errors
///
/// Returns `ArgsError` for help, unknown flags, missing values, invalid
/// timestamp, negative limit, or unreadable env defaults.
pub fn parse_maintain_args<I: IntoIterator<Item = String>>(
    args: I,
) -> Result<MaintainConfig, ArgsError> {
    let mut database_url: Option<String> = None;
    let mut model: Option<String> = None;
    let mut scope = ReconcileScope::MissingOnly;
    let mut limit: Option<i64> = None;

    let mut flags = Flags::new(args);
    while let Some(flag) = flags.next_flag()? {
        match flag.as_str() {
            "--missing-only" => scope = ReconcileScope::MissingOnly,
            "--include-stale" => scope = ReconcileScope::IncludeStale,
            "--database-url" => database_url = Some(flags.value("--database-url")?),
            "--model" => model = Some(flags.value("--model")?),
            "--limit" => {
                let value = flags.value("--limit")?;
                let parsed: i64 = value.parse().map_err(|err| {
                    ArgsError::Invalid(format!("invalid --limit {value:?}: {err}"))
                })?;
                if parsed < 0 {
                    return Err(ArgsError::Invalid("--limit must be nonnegative".into()));
                }
                limit = Some(parsed);
            }
            "--since" => {
                let value = flags.value("--since")?;
                let parsed = time::OffsetDateTime::parse(
                    &value,
                    &time::format_description::well_known::Rfc3339,
                )
                .map_err(|err| ArgsError::Invalid(format!("invalid --since {value:?}: {err}")))?;
                scope = ReconcileScope::Since(parsed);
            }
            other => return Err(unknown_flag(other)),
        }
    }

    let database_url = database_url.unwrap_or_else(database_url_from_env);

    Ok(MaintainConfig {
        database_url,
        model,
        scope,
        limit,
    })
}

/// What `maintain-blobs` needs, which is only where the database is.
///
/// The bucket comes from `PROXIIMA_S3_*` and not from a flag, because it must
/// be the SAME bucket the running host writes to. A `--bucket` flag would
/// let an operator reconcile a database against a store it has no relation
/// to and be told, truthfully and uselessly, that every artefact is missing.
pub struct MaintainBlobsConfig {
    pub database_url: String,
    /// Kept unless `--sweep-unnamed-objects` asks for the sweep.
    pub unnamed: UnnamedObjects,
}

impl std::fmt::Debug for MaintainBlobsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MaintainBlobsConfig")
            .field("database_url", &"<redacted>")
            .field("unnamed", &self.unnamed)
            .finish()
    }
}

/// # Errors
///
/// Returns `ArgsError` for help, unknown flags, or a missing value.
pub fn parse_maintain_blobs_args<I: IntoIterator<Item = String>>(
    args: I,
) -> Result<MaintainBlobsConfig, ArgsError> {
    let mut database_url: Option<String> = None;
    let mut unnamed = UnnamedObjects::Keep;
    let mut flags = Flags::new(args);
    while let Some(flag) = flags.next_flag()? {
        match flag.as_str() {
            "--database-url" => database_url = Some(flags.value("--database-url")?),
            "--sweep-unnamed-objects" => unnamed = UnnamedObjects::Owe,
            other => return Err(unknown_flag(other)),
        }
    }
    let database_url = database_url.unwrap_or_else(database_url_from_env);
    Ok(MaintainBlobsConfig {
        database_url,
        unnamed,
    })
}

/// # Errors
///
/// Returns `ArgsError` for help, unknown flags, missing values, an invalid
/// batch size, or when no action flag is given — destruction
/// must be an explicit operator choice, so there is no default action.
pub fn parse_storage_maintenance_args<I: IntoIterator<Item = String>>(
    args: I,
) -> Result<StorageMaintenanceConfig, ArgsError> {
    let mut database_url: Option<String> = None;
    let mut retry_cold_object_purges = false;
    let mut sweep_expired_uploads = false;
    let mut batch_size = DEFAULT_MAINTENANCE_BATCH;
    let mut dry_run = false;

    let mut flags = Flags::new(args);
    while let Some(flag) = flags.next_flag()? {
        match flag.as_str() {
            "--dry-run" => dry_run = true,
            "--database-url" => database_url = Some(flags.value("--database-url")?),
            "--batch-size" => {
                let value = flags.value("--batch-size")?;
                let parsed: u32 = value.parse().map_err(|err| {
                    ArgsError::Invalid(format!("invalid --batch-size {value:?}: {err}"))
                })?;
                batch_size = NonZeroU32::new(parsed)
                    .ok_or_else(|| ArgsError::Invalid("--batch-size must be positive".into()))?;
            }
            other => match StorageAction::parse(other) {
                Some(StorageAction::Retry) => retry_cold_object_purges = true,
                Some(StorageAction::Sweep) => sweep_expired_uploads = true,
                None => return Err(unknown_flag(other)),
            },
        }
    }

    // `Proxiima.ObjectMaintenance.storageActions`.
    if !retry_cold_object_purges && !sweep_expired_uploads {
        return Err(ArgsError::Invalid(format!(
            "maintain-storage requires {} or {}",
            StorageAction::Retry.flag(),
            StorageAction::Sweep.flag()
        )));
    }
    if sweep_expired_uploads && dry_run {
        return Err(ArgsError::Invalid(format!(
            "{} has no dry run",
            StorageAction::Sweep.flag()
        )));
    }

    let database_url = database_url.unwrap_or_else(database_url_from_env);

    Ok(StorageMaintenanceConfig {
        database_url,
        retry_cold_object_purges,
        sweep_expired_uploads,
        batch_size,
        dry_run,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_flag_returns_help() {
        let err = parse_args(["--help".to_string()]).expect_err("help");
        assert!(err.is_help());
    }

    #[test]
    fn non_loopback_bind_rejected() {
        let err = parse_args(["--bind".into(), "0.0.0.0:31415".into()]).expect_err("non-loopback");
        assert!(err.to_string().contains("loopback"));
    }

    /// An unknown flag is reported as unknown, with or without an argument after it, and the
    /// value of a flag is never the next flag.
    #[test]
    fn every_parser_names_an_unknown_flag_and_refuses_a_flag_as_a_value() {
        let unknown = |flags: &[&str]| {
            flags
                .iter()
                .map(|flag| (*flag).to_string())
                .collect::<Vec<_>>()
        };
        for flags in [unknown(&["--nonsense"]), unknown(&["--nonsense", "x"])] {
            for error in [
                parse_args(flags.clone()).expect_err("serve"),
                parse_migrate_args(flags.clone()).expect_err("migrate"),
                parse_maintain_args(flags.clone()).expect_err("maintain-embeddings"),
                parse_maintain_blobs_args(flags.clone()).expect_err("maintain-blobs"),
                parse_storage_maintenance_args(flags.clone()).expect_err("maintain-storage"),
            ] {
                assert!(
                    error.to_string().contains("unknown flag: --nonsense"),
                    "{error}"
                );
            }
        }
        let error = parse_storage_maintenance_args(unknown(&[
            "--retry-cold-object-purges",
            "--database-url",
            "--dry-run",
        ]))
        .expect_err("a flag is not a URL");
        assert!(
            error.to_string().contains("--database-url expects a value"),
            "{error}"
        );
        assert!(parse_args(unknown(&["--bind"])).is_err());
    }

    /// The top-level usage lists every subcommand whose own usage exists.
    #[test]
    fn the_top_usage_lists_each_subcommand_with_its_own_usage() {
        for usage in [
            MIGRATE_USAGE,
            MAINTAIN_USAGE,
            MAINTAIN_BLOBS_USAGE,
            STORAGE_MAINTENANCE_USAGE,
        ] {
            let line = usage.lines().next().expect("a usage line");
            let command = line.strip_prefix("Usage: ").expect("a Usage: line");
            assert!(USAGE.contains(&format!("  {command}\n")), "{command}");
        }
    }

    #[test]
    fn maintain_blobs_help_flag_returns_help() {
        let err = parse_maintain_blobs_args(["--help".to_string()]).expect_err("help");
        assert!(MAINTAIN_BLOBS_USAGE.contains("deletes nothing and repairs nothing directly"));
        assert!(MAINTAIN_BLOBS_USAGE.contains(
            "records purge debt for\na canonical object only an aborted or expired upload implies"
        ));
        assert!(!MAINTAIN_BLOBS_USAGE.contains("READ-ONLY"));
        assert!(!USAGE.contains("Read-only"));
        assert!(err.is_help());
    }

    #[test]
    fn maintain_blobs_takes_a_database_url_and_refuses_a_bucket() {
        let cfg = parse_maintain_blobs_args(["--database-url".into(), "postgres://x/y".into()])
            .expect("valid args");
        assert_eq!(cfg.database_url, "postgres://x/y");
        assert_eq!(cfg.unnamed, UnnamedObjects::Keep);
        let cfg =
            parse_maintain_blobs_args(["--sweep-unnamed-objects".into()]).expect("valid args");
        assert_eq!(cfg.unnamed, UnnamedObjects::Owe);

        // The bucket is deliberately NOT a flag: it must be the one the host
        // writes to, and a mismatched pair would report total loss with a
        // straight face. If this ever starts parsing, the usage text and the
        // reason in `MaintainBlobsConfig` are what to re-read.
        let err = parse_maintain_blobs_args(["--bucket".into(), "somewhere-else".into()])
            .expect_err("--bucket must not be accepted");
        assert!(!err.is_help(), "{err:?}");
    }

    #[test]
    fn maintain_help_flag_returns_help() {
        let err = parse_maintain_args(["--help".to_string()]).expect_err("help");
        assert!(err.is_help());
    }

    #[test]
    fn maintain_args_parse_scope_and_limit() {
        let cfg = parse_maintain_args([
            "--database-url".into(),
            "postgres://x/y".into(),
            "--model".into(),
            "custom-embed".into(),
            "--include-stale".into(),
            "--limit".into(),
            "50".into(),
        ])
        .expect("valid args");
        assert_eq!(cfg.database_url, "postgres://x/y");
        assert_eq!(cfg.model.as_deref(), Some("custom-embed"));
        assert_eq!(cfg.scope, ReconcileScope::IncludeStale);
        assert_eq!(cfg.limit, Some(50));
        assert!(
            parse_maintain_args(["--drain".into()]).is_err(),
            "the inline drain is gone; the serving process drains"
        );
    }

    #[test]
    fn storage_maintenance_help_flag_returns_help() {
        let err = parse_storage_maintenance_args(["--help".to_string()]).expect_err("help");
        assert!(err.is_help());
        assert!(STORAGE_MAINTENANCE_USAGE.contains("PROXIIMA_S3_*"));
    }

    #[test]
    fn storage_maintenance_requires_an_action_flag() {
        let err = parse_storage_maintenance_args(["--dry-run".to_string()]).expect_err("no action");
        assert!(err.to_string().contains("--retry-cold-object-purges"));
    }

    #[test]
    fn storage_maintenance_cold_purge_retry_is_an_explicit_action() {
        let cfg = parse_storage_maintenance_args([
            "--retry-cold-object-purges".to_string(),
            "--batch-size".to_string(),
            "17".to_string(),
            "--dry-run".to_string(),
        ])
        .expect("retry alone is a valid bounded pass");
        assert!(cfg.retry_cold_object_purges);
        assert_eq!(cfg.batch_size.get(), 17);
        assert!(cfg.dry_run);
    }

    #[test]
    fn storage_maintenance_sweep_is_an_action_without_a_dry_run() {
        let cfg = parse_storage_maintenance_args(["--sweep-expired-uploads".to_string()])
            .expect("the sweep alone is a valid pass");
        assert!(cfg.sweep_expired_uploads);
        assert!(!cfg.retry_cold_object_purges);
        let err = parse_storage_maintenance_args([
            "--sweep-expired-uploads".to_string(),
            "--dry-run".to_string(),
        ])
        .expect_err("no dry run");
        assert!(err.to_string().contains("no dry run"));
        assert!(STORAGE_MAINTENANCE_USAGE.contains("--sweep-expired-uploads"));
    }

    #[test]
    fn storage_actions_match_ledger_vectors() {
        let vectors: serde_json::Value = serde_json::from_str(include_str!(
            "../../../crates/core/tests/ledger_vectors.json"
        ))
        .unwrap();
        let rows = vectors["Proxiima.ObjectMaintenance.storageActions"]
            .as_array()
            .unwrap();
        assert!(!rows.is_empty());
        for row in rows {
            let action = row["in"][0].as_str().unwrap();
            let dry_run = row["in"][1].as_bool().unwrap();
            let mut args = vec!["--database-url", "postgres://localhost/test"];
            let retry = matches!(action, "retry" | "both");
            let sweep = matches!(action, "sweep" | "both");
            if retry {
                args.push(StorageAction::Retry.flag());
            }
            if sweep {
                args.push(StorageAction::Sweep.flag());
            }
            if dry_run {
                args.push("--dry-run");
            }
            match parse_storage_maintenance_args(args.into_iter().map(str::to_owned)) {
                Ok(config) => {
                    assert_eq!(row["out"]["ok"], action);
                    assert_eq!(config.retry_cold_object_purges, retry);
                    assert_eq!(config.sweep_expired_uploads, sweep);
                    assert_eq!(config.dry_run, dry_run);
                }
                Err(err) if err.to_string().contains("requires") => {
                    assert_eq!(row["out"]["error"], "missingAction");
                }
                Err(err) => {
                    assert!(err.to_string().contains("has no dry run"), "{err}");
                    assert_eq!(row["out"]["error"], "sweepDryRun");
                }
            }
        }
    }

    #[test]
    fn storage_maintenance_batch_size_must_be_positive() {
        let err = parse_storage_maintenance_args([
            "--retry-cold-object-purges".into(),
            "--batch-size".into(),
            "0".into(),
        ])
        .expect_err("zero batch");
        assert!(err.to_string().contains("--batch-size must be positive"));
    }

    #[test]
    fn storage_maintenance_batch_size_refuses_what_u32_cannot_hold() {
        for value in ["-1", "4294967296", "many"] {
            let err = parse_storage_maintenance_args([
                "--sweep-expired-uploads".into(),
                "--batch-size".into(),
                value.into(),
            ])
            .expect_err(value);
            assert!(err.to_string().contains("invalid --batch-size"), "{err}");
        }
    }
}
