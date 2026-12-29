use proxiima_core::embedding::EmbeddingClient;
use proxiima_core::protocol::tool as protocol_tool;
use proxiima_core::protocol::{action as protocol_action, resource as protocol_resource};

use super::*;
use proxiima_core::ToolName;

const PROXIIMA_EMBED_API_KEY: &str = settings::PROXIIMA_EMBED_API_KEY.name();
const PROXIIMA_EMBED_BASE_URL: &str = settings::PROXIIMA_EMBED_BASE_URL.name();
const PROXIIMA_EMBED_DIM: &str = settings::PROXIIMA_EMBED_DIM.name();
const PROXIIMA_EMBED_MATRYOSHKA: &str = settings::PROXIIMA_EMBED_MATRYOSHKA.name();
const PROXIIMA_EMBED_MAX_INPUT_CHARS: &str = settings::PROXIIMA_EMBED_MAX_INPUT_CHARS.name();
const PROXIIMA_EMBED_MODEL: &str = settings::PROXIIMA_EMBED_MODEL.name();
const PROXIIMA_EMBED_QUERY_INSTRUCTION: &str = settings::PROXIIMA_EMBED_QUERY_INSTRUCTION.name();
const PROXIIMA_EMBED_ROUTER_URL: &str = settings::PROXIIMA_EMBED_ROUTER_URL.name();
const PROXIIMA_TOOL_ALLOW: &str = settings::PROXIIMA_TOOL_ALLOW.name();
const PROXIIMA_TOOL_DENY: &str = settings::PROXIIMA_TOOL_DENY.name();
const PROXIIMA_TOOL_PROFILE: &str = settings::PROXIIMA_TOOL_PROFILE.name();

fn key(text: &str) -> ScopeKey {
    ScopeKey::parse(text).expect("a scope key")
}

fn tool(name: &str) -> ToolName {
    ToolName::parse(name).expect("a tool name")
}

#[test]
fn an_argument_failure_asks_for_its_own_usage_or_is_reported() {
    let error = cli_error(|| "sub usage".to_owned())(ArgsError::Help);
    assert_eq!(error.help_text(), Some("sub usage".to_owned()));
    let error = cli_error(|| "sub usage".to_owned())(ArgsError::Invalid("bad flag".into()));
    assert!(!error.is_help());
    assert_eq!(error.to_string(), "bad flag");
}

#[test]
fn import_takes_one_archive_path() {
    let parse = |args: &[&str]| parse_import_args(args.iter().map(|arg| (*arg).to_owned()));
    let config = parse(&["export.zip", "--database-url", "postgresql:///fixture"]).unwrap();
    assert_eq!(config.archive, std::path::Path::new("export.zip"));
    assert_eq!(config.database_url, "postgresql:///fixture");
    assert!(matches!(parse(&["--help"]), Err(ArgsError::Help)));
    for args in [
        &[][..],
        &["--database-url"][..],
        &["--unknown"][..],
        &["one.zip", "two.zip"][..],
    ] {
        assert!(matches!(parse(args), Err(ArgsError::Invalid(_))));
    }
}

#[test]
fn receipt_output_failure_reports_a_committed_import_with_its_own_exit_code() {
    let receipt = OwnerImportReceipt {
        owner: UserId::new(uuid::Uuid::nil()).into(),
        written: std::collections::BTreeMap::new(),
        left: std::collections::BTreeMap::new(),
        endpoints: 0,
    };
    let output = io::BufWriter::new(&mut [][..]);
    let err = write_import_receipt(output, &receipt).expect_err("receipt flush fails");
    assert!(matches!(err, CliError::ImportReceipt(_)));
    assert!(err.to_string().contains("the import committed"));
    assert_eq!(err.exit_code(), ExitCode::from(2));
}

#[test]
fn the_purge_report_names_foreign_stores() {
    let mut outcome = ColdPurgeRetryOutcome::default();
    outcome.selected = 3;
    outcome.purged = 2;
    outcome.absent = 1;
    outcome.deferred = 4;
    outcome.foreign = 5;
    outcome.foreign_stores = vec![(
        proxiima_core::ObjectStoreId::operator("other").expect("valid id"),
        5,
    )];
    let lines = cold_purge_retry_report(&outcome, "");
    assert_eq!(
        lines,
        vec![
            "cold-object-purge: selected=3 purged=2 absent=1 failed=0 due=0 deferred=4 \
                 stuck=0 foreign=5"
                .to_owned(),
            "cold-object-purge: foreign store=s3:id/other debts=5".to_owned(),
        ]
    );
}

#[test]
fn a_stuck_debt_is_named_with_its_owner_and_last_error() {
    let owner = proxiima_core::OwnerId::from(uuid::Uuid::nil());
    assert_eq!(
        stuck_debt_line(
            "objects/k",
            Some(&owner),
            9,
            &"2026-10-19 20:00:00 +00:00:00",
            Some("access denied"),
        ),
        "cold-object-purge: stuck key=objects/k \
             owner=00000000-0000-0000-0000-000000000000 attempts=9 \
             next_attempt_at=2026-10-19 20:00:00 +00:00:00 last_error=access denied"
    );
    assert_eq!(
        stuck_debt_line("objects/k", None, 8, &"t", None),
        "cold-object-purge: stuck key=objects/k owner=- attempts=8 next_attempt_at=t \
             last_error=-"
    );
}

fn keys<const N: usize>(ids: [&str; N]) -> Vec<ScopeKey> {
    ids.map(key).to_vec()
}

/// The registry `registered_tool_ids` reads: this build's.
fn frozen_registry() -> proxiima_core::SpiiceRegistryFrozen {
    build_frozen_registry().expect("register and freeze")
}

/// Every registered key served to an unrestricted caller, judged by the
/// same combined policy and exact declaration as invocation.
fn admitted(
    frozen: &proxiima_core::SpiiceRegistryFrozen,
    scope: &ServedSurface,
) -> BTreeSet<String> {
    let capabilities = proxiima_core::CapabilitySet {
        tool_scope: proxiima_core::ToolScope::All,
        served_surface: scope.clone(),
    };
    proxiima_core::canonical_scope_keys(frozen)
        .into_iter()
        .filter(|key| match key {
            ScopeKey::Tool(tool) => capabilities.admits(
                key,
                frozen
                    .mcp_tool(tool.as_str())
                    .expect("registered")
                    .declaration(None),
            ),
            ScopeKey::Action { tool, action, .. } => capabilities.admits_action(
                tool,
                action,
                frozen
                    .mcp_tool(tool.as_str())
                    .expect("registered")
                    .declaration(Some(action.as_str())),
            ),
            ScopeKey::Resource(resource)
                if *resource == proxiima_core::catalog::how_to_resource_key() =>
            {
                capabilities.admits(key, proxiima_core::catalog::how_to_resource_declaration())
            }
            ScopeKey::Resource(resource) => capabilities.admits(
                key,
                all_core_resources()
                    .find(|contract| contract.key() == *resource)
                    .expect("a core resource")
                    .declaration(),
            ),
        })
        .map(|key| key.to_string())
        .collect()
}

fn configured(surface: &ServedSurface, key: &ScopeKey) -> bool {
    match surface {
        ServedSurface::All => true,
        ServedSurface::Palette(keys) => keys.contains(key),
    }
}

fn configured_group(surface: &ServedSurface, tool: &proxiima_core::ToolName) -> bool {
    match surface {
        ServedSurface::All => true,
        ServedSurface::Palette(keys) => keys.iter().any(|key| match key {
            ScopeKey::Tool(held) | ScopeKey::Action { tool: held, .. } => held == tool,
            ScopeKey::Resource(_) => false,
        }),
    }
}

/// Hand-built registered keys, none of them a read no palette narrows.
fn registered(all: Vec<ScopeKey>) -> RegisteredKeys {
    RegisteredKeys {
        all,
        served_reads: Vec::new(),
    }
}

fn composition_vectors(declaration: &str) -> Vec<serde_json::Value> {
    let ledger: serde_json::Map<String, serde_json::Value> = serde_json::from_str(include_str!(
        "../../../crates/core/tests/ledger_vectors.json"
    ))
    .expect("generated ledger vectors");
    serde_json::from_value(
        ledger
            .get(declaration)
            .cloned()
            .expect("decision missing from ledger"),
    )
    .expect("decision vector shape")
}

fn build_app<'env>(
    config: McpConfig,
    lookup: impl Fn(&str) -> Option<String> + Send + Sync + 'env,
) -> Result<Proxiima<'env, ProxiimaMcpApp>, CliError> {
    let platform = config.database_url.clone();
    super::build_app(config, move |key: &str| {
        lookup(key)
            .or_else(|| (key == "PROXIIMA_PLATFORM_DATABASE_URL").then(|| platform.clone()))
            .or_else(|| (key == "PROXIIMA_STORE_NUMBER").then(|| "0".into()))
    })
}

fn config() -> McpConfig {
    McpConfig {
        database_url: DEFAULT_DATABASE_URL.to_string(),
        bind: Some(DEFAULT_BIND.parse().expect("valid bind")),
    }
}

fn pairs<'a>(pairs: &'a [(&'a str, String)]) -> impl Fn(&str) -> Option<String> + 'a {
    move |key| {
        pairs
            .iter()
            .find(|(name, _)| *name == key)
            .map(|(_, value)| value.clone())
    }
}

/// The environment `migrate` and the maintenance commands read on a
/// split-role database: its platform URL, store number 0, and an S3 block
/// whose endpoint nothing serves (`maintain-blobs` requires one).
fn command_env(platform_url: &str) -> Vec<(&'static str, String)> {
    vec![
        ("PROXIIMA_PLATFORM_DATABASE_URL", platform_url.to_owned()),
        ("PROXIIMA_STORE_NUMBER", "0".to_owned()),
        ("PROXIIMA_S3_BUCKET", "unused".to_owned()),
        ("PROXIIMA_S3_REGION", "us-east-1".to_owned()),
        ("PROXIIMA_S3_ACCESS_KEY_ID", "unused".to_owned()),
        ("PROXIIMA_S3_SECRET_ACCESS_KEY", "unused".to_owned()),
        ("PROXIIMA_S3_ENDPOINT_URL", "http://127.0.0.1:1".to_owned()),
    ]
}

/// [`command_env`] plus the server's own settings, as a migrate job or a
/// maintenance cron sharing the server's environment sees them: a
/// listener, an OIDC issuer nothing answers, a tool profile, the embedding
/// block, and runtime grants. Serving refuses this environment before
/// storage — an exposed listener with no allowed origin, and a zero body
/// limit — so a command that applied it would fail too.
fn serving_env(platform_url: &str) -> Vec<(&'static str, String)> {
    let mut env = command_env(platform_url);
    env.extend([
        ("PROXIIMA_MCP_BIND", "0.0.0.0:0".to_owned()),
        ("PROXIIMA_EXPOSE_NETWORK", "true".to_owned()),
        ("PROXIIMA_MAX_REQUEST_BODY_BYTES", "0".to_owned()),
        (
            "PROXIIMA_OIDC_ISSUER",
            "http://127.0.0.1:1/issuer".to_owned(),
        ),
        ("PROXIIMA_OIDC_AUDIENCE", "proxiima".to_owned()),
        (
            "PROXIIMA_PUBLIC_URL",
            "https://proxiima.invalid/".to_owned(),
        ),
        ("PROXIIMA_TOOL_PROFILE", "full".to_owned()),
        (
            "PROXIIMA_EMBED_BASE_URL",
            "http://127.0.0.1:1/v1".to_owned(),
        ),
        ("PROXIIMA_EMBED_MODEL", "maintenance-model".to_owned()),
        ("PROXIIMA_EMBED_API_KEY", "unused".to_owned()),
        ("PROXIIMA_EMBED_WORKER_INTERVAL_SECONDS", "5".to_owned()),
        ("PROXIIMA_RUNTIME_GRANTS", "true".to_owned()),
    ]);
    env
}

/// The core migration ledger, empty while it does not exist.
async fn core_ledger(admin: &sqlx::PgPool) -> Vec<(i64, Vec<u8>)> {
    let exists: bool =
        sqlx::query_scalar("SELECT to_regclass('public._sqlx_migrations') IS NOT NULL")
            .fetch_one(admin)
            .await
            .expect("catalog read");
    if !exists {
        return Vec::new();
    }
    sqlx::query_as("SELECT version, checksum FROM public._sqlx_migrations ORDER BY version")
        .fetch_all(admin)
        .await
        .expect("ledger read")
}

/// Run every maintenance command on `runtime_url` under `env` and assert
/// each refuses with [`ProxiimaError::MigrationRequired`].
async fn assert_each_maintenance_command_requires_migrate(
    runtime_url: &str,
    env: &[(&str, String)],
) {
    let lookup = pairs(env);
    let refusals = [
        (
            "maintain-embeddings",
            run_maintain(
                MaintainConfig {
                    database_url: runtime_url.to_owned(),
                    model: Some("maintenance-model".to_owned()),
                    scope: ReconcileScope::MissingOnly,
                    limit: None,
                },
                &lookup,
            )
            .await,
        ),
        (
            "maintain-storage",
            run_maintain_storage(
                StorageMaintenanceConfig {
                    database_url: runtime_url.to_owned(),
                    retry_cold_object_purges: true,
                    sweep_expired_uploads: false,
                    batch_size: NonZeroU32::MIN,
                    dry_run: true,
                },
                &lookup,
            )
            .await,
        ),
        (
            "maintain-blobs",
            run_maintain_blobs(
                MaintainBlobsConfig {
                    database_url: runtime_url.to_owned(),
                    unnamed: proxiima::UnnamedObjects::Keep,
                },
                &lookup,
            )
            .await,
        ),
    ];
    for (command, refusal) in refusals {
        assert!(
            matches!(
                refusal,
                Err(CliError::Runtime(ProxiimaError::MigrationRequired { .. }))
            ),
            "{command}: {refusal:?}"
        );
    }
}

/// Maintenance validates and never migrates: against a database that was
/// never migrated, and against one whose core lane is a migration behind,
/// each command refuses with the typed variant and leaves the ledger as
/// it was. After `migrate`, they run from the environment alone.
#[tokio::test]
async fn maintenance_commands_refuse_a_database_migrate_has_not_brought_current() {
    let db = proxiima_pg_testkit::SplitRoleDb::create("proxiima_mcp_maintenance_validates", &[])
        .await
        .expect("PG required for tests");
    let admin = sqlx::PgPool::connect(&db.admin_url())
        .await
        .expect("admin pool");
    let env = command_env(db.platform_url());

    assert_each_maintenance_command_requires_migrate(db.runtime_url(), &env).await;
    assert_eq!(
        core_ledger(&admin).await,
        Vec::new(),
        "nothing was migrated"
    );

    run_migrate(
        MigrateConfig {
            database_url: db.runtime_url().to_owned(),
        },
        pairs(&env),
    )
    .await
    .expect("migrate");
    // The store number and every other setting come from the
    // environment: no command sets one in code.
    run_maintain(
        MaintainConfig {
            database_url: db.runtime_url().to_owned(),
            model: Some("maintenance-model".to_owned()),
            scope: ReconcileScope::MissingOnly,
            limit: None,
        },
        pairs(&env),
    )
    .await
    .expect("maintain-embeddings on a migrated database");
    run_maintain_storage(
        StorageMaintenanceConfig {
            database_url: db.runtime_url().to_owned(),
            retry_cold_object_purges: true,
            sweep_expired_uploads: false,
            batch_size: NonZeroU32::MIN,
            dry_run: true,
        },
        pairs(&env),
    )
    .await
    .expect("maintain-storage on a migrated database");
    maintenance_app(db.runtime_url().to_owned(), pairs(&env))
        .into_app()
        .build()
        .await
        .expect("maintain-blobs boots from the environment")
        .shutdown()
        .await;

    sqlx::query(
        "DELETE FROM public._sqlx_migrations \
             WHERE version = (SELECT max(version) FROM public._sqlx_migrations)",
    )
    .execute(&admin)
    .await
    .expect("an older release's ledger");
    let older = core_ledger(&admin).await;
    assert_each_maintenance_command_requires_migrate(db.runtime_url(), &env).await;
    assert_eq!(
        core_ledger(&admin).await,
        older,
        "maintenance migrated nothing"
    );
    admin.close().await;
}

/// The maintenance commands validate on `PROXIIMA_MIGRATION_DATABASE_URL`
/// when it is set: with it on a port nothing listens on, they fail though
/// the platform URL reaches a migrated database.
#[tokio::test]
async fn maintenance_validates_on_the_migration_url() {
    let db = proxiima_pg_testkit::SplitRoleDb::create("proxiima_mcp_maintenance_url", &[])
        .await
        .expect("PG required for tests");
    let mut env = command_env(db.platform_url());
    run_migrate(
        MigrateConfig {
            database_url: db.runtime_url().to_owned(),
        },
        pairs(&env),
    )
    .await
    .expect("migrate");
    let mut unreachable = reqwest::Url::parse(db.platform_url()).expect("fixture URL");
    unreachable
        .set_host(Some("127.0.0.1"))
        .expect("a postgres URL takes a host");
    unreachable
        .set_port(Some(1))
        .expect("a postgres URL takes a port");
    env.extend([
        ("PROXIIMA_MIGRATION_DATABASE_URL", unreachable.to_string()),
        ("PROXIIMA_PG_ACQUIRE_TIMEOUT_SECS", "1".to_owned()),
    ]);
    let refused = maintenance_app(db.runtime_url().to_owned(), pairs(&env))
        .connect_storage()
        .await
        .expect_err("validation connects to the migration URL");
    assert!(matches!(refused, ProxiimaError::Storage(_)), "{refused}");
}

/// `migrate` in the server's environment applies only its storage
/// settings: the serving settings that refuse a server neither fail nor
/// reach it, and `PROXIIMA_RUNTIME_GRANTS` is honoured — read, it refuses
/// a runtime URL that connects as the platform role.
#[tokio::test]
async fn migrate_in_the_serving_environment_applies_only_storage_settings() {
    let db = proxiima_pg_testkit::SplitRoleDb::create("proxiima_mcp_migrate_serving_env", &[])
        .await
        .expect("PG required for tests");
    let env = serving_env(db.platform_url());
    let serving = build_app(
        McpConfig {
            database_url: db.runtime_url().to_owned(),
            bind: None,
        },
        pairs(&env),
    )
    .expect("the serving app reads the environment")
    .build()
    .await;
    assert!(
        matches!(
            serving,
            Err(ProxiimaError::Config(_) | ProxiimaError::Security(_))
        ),
        "serving refuses this environment before storage"
    );

    run_migrate(
        MigrateConfig {
            database_url: db.runtime_url().to_owned(),
        },
        pairs(&env),
    )
    .await
    .expect("migrate ignores the serving settings");
    let one_role = run_migrate(
        MigrateConfig {
            database_url: db.platform_url().to_owned(),
        },
        pairs(&env),
    )
    .await;
    assert!(
        matches!(
            &one_role,
            Err(CliError::Runtime(ProxiimaError::Config(message)))
                if message.contains("runtime grants require split roles")
        ),
        "{one_role:?}"
    );
}

/// `maintain-embeddings` and `maintain-storage` in the server's
/// environment run on its storage settings alone.
#[tokio::test]
async fn storage_maintenance_in_the_serving_environment_applies_only_storage_settings() {
    let db = proxiima_pg_testkit::SplitRoleDb::create("proxiima_mcp_storage_serving_env", &[])
        .await
        .expect("PG required for tests");
    let env = serving_env(db.platform_url());
    run_migrate(
        MigrateConfig {
            database_url: db.runtime_url().to_owned(),
        },
        pairs(&command_env(db.platform_url())),
    )
    .await
    .expect("migrate");
    run_maintain(
        MaintainConfig {
            database_url: db.runtime_url().to_owned(),
            model: None,
            scope: ReconcileScope::MissingOnly,
            limit: None,
        },
        pairs(&env),
    )
    .await
    .expect("maintain-embeddings takes its model from PROXIIMA_EMBED_MODEL");
    run_maintain_storage(
        StorageMaintenanceConfig {
            database_url: db.runtime_url().to_owned(),
            retry_cold_object_purges: true,
            sweep_expired_uploads: false,
            batch_size: NonZeroU32::MIN,
            dry_run: true,
        },
        pairs(&env),
    )
    .await
    .expect("maintain-storage ignores the serving settings");
    run_maintain_storage(
        StorageMaintenanceConfig {
            database_url: db.runtime_url().to_owned(),
            retry_cold_object_purges: true,
            sweep_expired_uploads: true,
            batch_size: NonZeroU32::MIN,
            dry_run: false,
        },
        pairs(&env),
    )
    .await
    .expect("one-shot S3 maintenance can sweep and drain an empty store");

    // The embedding runtime policy is a storage setting: the storage
    // maintenance reconciles and reports by carries it.
    let mut with_policy = env.clone();
    with_policy.push((
        "PROXIIMA_EMBED_STALE_CLAIM_TIMEOUT_SECONDS",
        "1800".to_owned(),
    ));
    let storage = maintenance_app(db.runtime_url().to_owned(), pairs(&with_policy))
        .connect_storage()
        .await
        .expect("validated storage");
    assert_eq!(
        storage
            .into_pg_storage_for_tests()
            .embedding_runtime_policy()
            .stale_claim_timeout(),
        std::time::Duration::from_mins(30)
    );
    let mut malformed_policy = env;
    malformed_policy.push((
        "PROXIIMA_EMBED_STALE_CLAIM_TIMEOUT_SECONDS",
        "soon".to_owned(),
    ));
    let malformed = run_maintain(
        MaintainConfig {
            database_url: db.runtime_url().to_owned(),
            model: None,
            scope: ReconcileScope::MissingOnly,
            limit: None,
        },
        &pairs(&malformed_policy),
    )
    .await;
    assert!(
        matches!(malformed, Err(CliError::Runtime(ProxiimaError::Config(_)))),
        "{malformed:?}"
    );
}

/// `maintain-blobs` boots the runtime in the server's environment without
/// serving: no MCP router is assembled, and no authenticator.
#[tokio::test]
async fn maintain_blobs_in_the_serving_environment_boots_without_serving() {
    let db = proxiima_pg_testkit::SplitRoleDb::create("proxiima_mcp_blobs_serving_env", &[])
        .await
        .expect("PG required for tests");
    let env = serving_env(db.platform_url());
    run_migrate(
        MigrateConfig {
            database_url: db.runtime_url().to_owned(),
        },
        pairs(&command_env(db.platform_url())),
    )
    .await
    .expect("migrate");
    let built = maintenance_app(db.runtime_url().to_owned(), pairs(&env))
        .into_app()
        .configure(|b| b.s3(required_s3(&pairs(&env)).expect("the S3 block")))
        .build()
        .await
        .expect("maintain-blobs boots in the serving environment");
    assert!(built.service().is_none(), "no MCP router");
    assert!(built.mcp_edge().is_none(), "no MCP edge");
    built.shutdown().await;
}

#[test]
fn the_canonical_listener_default_matches_the_ledger() {
    let (config, _) = ProxiimaMcpApp::configure(RuntimeBuilder::default())
        .store_number(0)
        .platform_database_url(DEFAULT_DATABASE_URL)
        .authenticator_with_platform_scope(|_| unreachable!("resolution does not boot"))
        .served_surface(ServedSurface::All)
        .resolve()
        .expect("the canonical app resolves");
    assert_eq!(
        config.mcp.expect("the canonical app has a listener").bind,
        proxiima_core::ledger!(Proxiima.Transport.canonicalBind)
            .parse::<std::net::SocketAddr>()
            .expect("the ledger bind is a socket address")
    );
}

/// The maintenance runtime resolves with no environment: its app names
/// the required tool scope, empty, and starts no listener.
#[test]
fn maintenance_app_resolves_without_env_and_serves_nothing() {
    let (config, _) = MaintenanceApp::configure(RuntimeBuilder::default())
        .database_url(DEFAULT_DATABASE_URL)
        .store_number(0)
        .platform_database_url(DEFAULT_DATABASE_URL)
        .resolve()
        .expect("the maintenance app resolves");
    assert_eq!(config.served_surface, ServedSurface::Palette(Vec::new()));
    assert!(config.mcp.is_none());
}

/// Every id `registered_tool_ids` produces resolves back against the
/// registry that produced it, and every registered tool contributes at
/// least one — so a dispatcher is named by its leaves and a flat tool by
/// its bare id, whoever registered it.
///
/// The claim underneath is that the descriptor is the enumeration: a
/// *spiice* dispatcher must contribute its leaves, so
/// `PROXIIMA_TOOL_ALLOW=spiice:action` resolves and
/// `PROXIIMA_TOOL_PROFILE=full` grants it leaf by leaf.
#[test]
fn registered_ids_carry_a_spiice_dispatchers_leaves() {
    let mut registry = SpiiceRegistry::new();
    <ProxiimaMcpApp as SpiiceBundle>::register(&mut registry).expect("register");
    let frozen = registry.try_freeze().expect("freeze");
    let ids = registered_tool_ids()
        .expect("ids derive from the same registry")
        .all;

    for id in &ids {
        match id {
            ScopeKey::Resource(resource)
                if *resource == proxiima_core::catalog::how_to_resource_key() =>
            {
                assert_eq!(id.to_string(), protocol_resource::HOW_TO);
                assert!(proxiima_core::catalog::how_to_resource_declaration().is_read());
            }
            ScopeKey::Resource(_) => {
                assert!(
                    all_core_resources().any(|resource| resource.scope_key == id.to_string()),
                    "{id} is a resource key no core resource declares",
                );
            }
            ScopeKey::Action { tool, action, .. } => {
                let descriptor = frozen
                    .mcp_tool(tool.as_str())
                    .unwrap_or_else(|| panic!("leaf {id} names an unregistered tool"));
                assert!(
                    descriptor
                        .action_arg_specs
                        .iter()
                        .map(|spec| spec.action)
                        .chain(descriptor.argv_action_specs.iter().map(|spec| spec.action))
                        .any(|declared| declared == action.as_str()),
                    "leaf {id} names an action {tool} does not declare",
                );
            }
            ScopeKey::Tool(tool) => {
                let descriptor = frozen
                    .mcp_tool(tool.as_str())
                    .unwrap_or_else(|| panic!("{id} is neither a registered tool nor a resource"));
                assert!(
                    descriptor.action_arg_specs.is_empty()
                        && descriptor.argv_action_specs.is_empty(),
                    "{id} dispatches actions and must be named by its leaves, not bare",
                );
            }
        }
    }

    for descriptor in frozen.list_mcp_tools() {
        let name = tool(descriptor.name);
        assert!(
            ids.iter().any(|id| match id {
                ScopeKey::Tool(held) | ScopeKey::Action { tool: held, .. } => *held == name,
                ScopeKey::Resource(_) => false,
            }),
            "{} is registered and contributes no scope id",
            descriptor.name,
        );
    }
}

#[tokio::test]
async fn app_construction_rejects_invalid_embedding_runtime_policy() {
    for (key, value) in [
        (
            proxiima_core::env::PROXIIMA_EMBED_REQUEST_TIMEOUT_SECONDS.name(),
            "0",
        ),
        (proxiima_core::env::PROXIIMA_EMBED_BATCH_SIZE.name(), "bad"),
        (
            proxiima_core::env::PROXIIMA_EMBED_WORKER_INTERVAL_SECONDS.name(),
            "3601",
        ),
        (
            proxiima_core::env::PROXIIMA_EMBED_STALE_CLAIM_TIMEOUT_SECONDS.name(),
            "120",
        ),
    ] {
        let err = build_app(config(), |candidate| {
            (candidate == key).then(|| value.to_string())
        })
        .expect_err("invalid embedding runtime policy must fail before boot");
        assert!(err.to_string().contains(key), "{key}: {err}");
    }
}

#[tokio::test]
async fn app_boot_resolves_pool_policy_from_its_injected_lookup() {
    let err = build_app(config(), |key| {
        (key == "PROXIIMA_PG_MAX_CONNECTIONS").then(|| "many".to_string())
    })
    .expect("canonical app accepts the lookup source")
    .build()
    .await
    .expect_err("canonical app boot must resolve pool policy from this lookup");

    assert!(
        err.to_string().contains("PROXIIMA_PG_MAX_CONNECTIONS=many"),
        "message: {err}"
    );
}

#[tokio::test]
async fn oidc_env_wires_authenticator_and_metadata() {
    build_app(config(), |key| match key {
        "PROXIIMA_OIDC_ISSUER" => Some("https://idp.test".into()),
        "PROXIIMA_OIDC_AUDIENCE" => Some("proxiima-mcp".into()),
        "PROXIIMA_PUBLIC_URL" => Some("https://proxiima.test".into()),
        "PROXIIMA_OIDC_SUBJECT_MAP_JSON" => Some(format!(
            r#"[{{"iss":"https://idp.test","sub":"subject-1","user_id":"{}"}}]"#,
            uuid::Uuid::nil()
        )),
        "PROXIIMA_OIDC_HTTP_TIMEOUT_SECONDS" => Some("17".into()),
        _ => None,
    })
    .expect("app builds with oidc env");
}

#[tokio::test]
async fn oidc_env_rejects_invalid_http_timeout() {
    let err = build_app(config(), |key| match key {
        "PROXIIMA_OIDC_ISSUER" => Some("https://idp.test".into()),
        "PROXIIMA_OIDC_AUDIENCE" => Some("proxiima-mcp".into()),
        "PROXIIMA_PUBLIC_URL" => Some("https://proxiima.test".into()),
        "PROXIIMA_OIDC_SUBJECT_MAP_JSON" => Some(format!(
            r#"[{{"iss":"https://idp.test","sub":"subject-1","user_id":"{}"}}]"#,
            uuid::Uuid::nil()
        )),
        "PROXIIMA_OIDC_HTTP_TIMEOUT_SECONDS" => Some("0".into()),
        _ => None,
    })
    .expect("builder accepts unresolved OIDC settings")
    .build()
    .await
    .expect_err("zero OIDC HTTP timeout must fail boot");
    assert!(
        err.to_string()
            .contains("PROXIIMA_OIDC_HTTP_TIMEOUT_SECONDS"),
        "message: {err}"
    );
}

#[tokio::test]
async fn oidc_env_wires_authenticator_with_issuer_aware_subject_map_json() {
    let subject_map_json = format!(
        r#"[{{"iss":"https://idp.test","sub":"subject-1","user_id":"{}"}}]"#,
        uuid::Uuid::nil()
    );
    build_app(config(), move |key| match key {
        "PROXIIMA_OIDC_ISSUER" => Some("https://idp.test".into()),
        "PROXIIMA_OIDC_AUDIENCE" => Some("proxiima-mcp".into()),
        "PROXIIMA_PUBLIC_URL" => Some("https://proxiima.test".into()),
        "PROXIIMA_OIDC_SUBJECT_MAP_JSON" => Some(subject_map_json.clone()),
        _ => None,
    })
    .expect("app builds with issuer-aware subject map json");
}

#[tokio::test]
async fn oidc_env_requires_a_subject_map_when_issuer_is_configured() {
    let err = build_app(config(), |key| match key {
        "PROXIIMA_OIDC_ISSUER" => Some("https://idp.test".into()),
        "PROXIIMA_OIDC_AUDIENCE" => Some("proxiima-mcp".into()),
        "PROXIIMA_PUBLIC_URL" => Some("https://proxiima.test".into()),
        _ => None,
    })
    .expect("builder accepts unresolved OIDC settings")
    .build()
    .await
    .expect_err("missing subject map must be rejected");
    assert!(
        err.to_string().contains("PROXIIMA_OIDC_SUBJECT_MAP_JSON"),
        "message: {err}"
    );
}

#[tokio::test]
async fn oidc_env_rejects_http_issuer_and_jwks_uri() {
    for insecure_key in ["PROXIIMA_OIDC_ISSUER", "PROXIIMA_OIDC_JWKS_URI"] {
        let result = build_app(config(), |key| match key {
            "PROXIIMA_OIDC_ISSUER" => Some(if insecure_key == "PROXIIMA_OIDC_ISSUER" {
                "http://idp.test".into()
            } else {
                "https://idp.test".into()
            }),
            "PROXIIMA_OIDC_JWKS_URI" if insecure_key == "PROXIIMA_OIDC_JWKS_URI" => {
                Some("http://idp.test/keys".into())
            }
            "PROXIIMA_OIDC_AUDIENCE" => Some("proxiima-mcp".into()),
            "PROXIIMA_PUBLIC_URL" => Some("https://proxiima.test".into()),
            _ => None,
        })
        .expect("builder accepts unresolved OIDC settings")
        .build()
        .await;
        let Err(err) = result else {
            panic!("http oidc URL must be rejected");
        };
        assert!(err.to_string().contains("must use https"), "message: {err}");
    }
}

#[test]
fn tool_profile_resolver_builds_deployment_scope() {
    let registered_ids = registered(keys([
        protocol_resource::MEMORY,
        protocol_resource::SCHEMAS,
        protocol_tool::CORE_SEARCH_MEMORIES,
        protocol_tool::CORE_MEMORY_SPACES,
        protocol_tool::CORE_MEMBERSHIP,
        protocol_tool::CORE_TRANSFER,
        protocol_action::CORE_MEMBERSHIP_ADD_MEMBER,
        protocol_action::CORE_MEMBERSHIP_REMOVE_MEMBER,
        protocol_tool::CORE_LIST_MEMBERS,
        protocol_action::CORE_TRANSFER_TO_OWNER,
        protocol_action::CORE_FACT_CITATION_OF_FACT,
        protocol_action::CORE_FACT_FACTS_CITING_OBJECT,
        protocol_tool::CORE_FORGET,
        protocol_tool::CORE_RESTORE,
        protocol_action::CORE_GOAL_SET,
        protocol_tool::CORE_PREVIEW_SHARE,
        protocol_action::CORE_SHARE_SHARE,
        protocol_action::CORE_SHARE_GIVE,
        protocol_action::CORE_SHARE_TAKE_BACK,
        "test-spiice_register_notebook",
        "test-spiice_emit_request",
    ]));

    // No PROXIIMA_TOOL_PROFILE => fail-closed `memory` default, NOT full.
    let default_scope =
        resolve_served_surface(None, None, None, &registered_ids).expect("default profile");
    for (name, expected) in [
        (protocol_tool::CORE_SEARCH_MEMORIES, true),
        (protocol_tool::CORE_TRANSFER, false),
        (protocol_tool::CORE_MEMBERSHIP, false),
        (protocol_action::CORE_TRANSFER_TO_OWNER, false),
    ] {
        assert_eq!(
            configured(&default_scope, &key(name)),
            expected,
            "default: {name}"
        );
    }

    // Explicit `full` still yields the whole surface.
    let full = resolve_served_surface(Some(protocol_profile::FULL), None, None, &registered_ids)
        .expect("full profile");
    assert_eq!(full, ServedSurface::All);

    let memory =
        resolve_served_surface(Some(protocol_profile::MEMORY), None, None, &registered_ids)
            .expect("memory profile");
    for (name, expected) in [
        (protocol_tool::CORE_SEARCH_MEMORIES, true),
        (protocol_tool::CORE_MEMORY_SPACES, true),
        (protocol_resource::MEMORY, true),
        (protocol_resource::SCHEMAS, true),
        (protocol_action::CORE_FACT_CITATION_OF_FACT, true),
        (protocol_action::CORE_FACT_FACTS_CITING_OBJECT, true),
        (protocol_tool::CORE_FORGET, true),
        (protocol_tool::CORE_RESTORE, true),
        (protocol_tool::CORE_MEMBERSHIP, false),
        (protocol_tool::CORE_TRANSFER, false),
        (protocol_action::CORE_MEMBERSHIP_ADD_MEMBER, false),
        (protocol_action::CORE_MEMBERSHIP_REMOVE_MEMBER, false),
        (protocol_tool::CORE_LIST_MEMBERS, false),
        (protocol_action::CORE_TRANSFER_TO_OWNER, false),
        (protocol_action::CORE_SHARE_SHARE, false),
        (protocol_action::CORE_SHARE_GIVE, false),
        (protocol_action::CORE_SHARE_TAKE_BACK, true),
    ] {
        assert_eq!(configured(&memory, &key(name)), expected, "memory: {name}");
    }
    assert!(!configured_group(
        &memory,
        &tool(protocol_tool::CORE_MEMBERSHIP)
    ));
    assert!(!configured_group(
        &memory,
        &tool(protocol_tool::CORE_TRANSFER)
    ));

    // A spiice's tools are not in the memory keep set; an allow entry
    // adds one back.
    assert!(!configured(&memory, &key("test-spiice_register_notebook")));
    assert!(configured(&memory, &key(protocol_action::CORE_GOAL_SET)));
    assert!(!configured(&memory, &key("test-spiice_emit_request")));

    let overridden = resolve_served_surface(
        Some(protocol_profile::MEMORY),
        Some("test-spiice_emit_request"),
        Some(protocol_resource::MEMORY),
        &registered_ids,
    )
    .expect("overridden memory profile");
    assert!(!configured(&overridden, &key(protocol_resource::MEMORY)));
    assert!(configured(&overridden, &key("test-spiice_emit_request")));
}

/// The guide of the default profile teaches a person's agent to take a
/// sentence back and not to share, which only the full profile serves.
#[test]
fn share_actions_are_taught_where_they_are_served() {
    let registered = registered_tool_ids().expect("registered ids");
    for (profile, taught) in [
        (None, ["take_back"].as_slice()),
        (
            Some(protocol_profile::FULL),
            &["share", "give", "take_back"],
        ),
    ] {
        let served =
            resolve_served_surface(profile, None, None, &registered).expect("a served surface");
        let mut admitted = admitted(&frozen_registry(), &served);
        assert!(admitted.contains(protocol_tool::CORE_PREVIEW_SHARE));
        admitted.insert(protocol_tool::CORE_SHARE.to_owned());
        let keys: BTreeSet<&str> = admitted.iter().map(String::as_str).collect();
        let guide = proxiima::host::how_to_markdown(&keys, &keys);
        for action in ["share", "give", "take_back"] {
            let named = guide.contains(&format!("`{action}`"));
            assert_eq!(named, taught.contains(&action), "{profile:?}: {action}");
        }
        assert_eq!(guide.contains("Hand a decision"), taught.len() > 1);
        assert_eq!(
            guide.contains(protocol_tool::CORE_PREVIEW_SHARE),
            taught.len() > 1
        );
    }
}

#[test]
fn profile_denial_replays_ledger_vectors() {
    for row in composition_vectors("Proxiima.Composition.profileDenial") {
        let input = row["in"].as_array().expect("profile input");
        let registered_input = input[0].as_bool().expect("registered input");
        let mandatory_input = input[1].as_bool().expect("mandatory input");
        let expected = row["out"].as_bool().expect("profile output");
        let key_name = "test-profile-key";
        let registered = registered_input.then(|| key(key_name));
        let mandatory = mandatory_input.then(|| key(key_name));
        let fixture = RegisteredKeys {
            all: registered.into_iter().collect(),
            served_reads: mandatory.into_iter().collect(),
        };
        let resolved = resolve_served_surface(
            Some(protocol_profile::MEMORY),
            None,
            Some(key_name),
            &fixture,
        );
        assert_eq!(
            resolved.is_ok(),
            expected,
            "registered={registered_input}, mandatory={mandatory_input}"
        );
    }
}

/// `PROXIIMA_TOOL_PROFILE=code` is a startup refusal that names the
/// profiles there are, not a silent fallback to another palette.
#[test]
fn tool_profile_code_is_refused_naming_the_valid_profiles() {
    let err = resolve_served_surface(Some("code"), None, None, &RegisteredKeys::default())
        .expect_err("the code profile is gone");
    let message = err.to_string();
    assert!(
        message.contains(PROXIIMA_TOOL_PROFILE)
            && message.contains("\"memory\"")
            && message.contains("\"full\"")
            && !message.contains("\"code\" or"),
        "{message}"
    );
}

/// The shipped host links no spiice: its frozen registry stores into
/// the core schema only, under every feature set.
#[test]
fn the_default_host_links_no_spiice() {
    assert_eq!(
        proxiima::host::composed_schema_names(&frozen_registry()),
        ["proxiima_core"]
    );
}

#[test]
fn unknown_tool_profile_fails_closed() {
    let err = resolve_served_surface(Some("unknown"), None, None, &RegisteredKeys::default())
        .expect_err("unknown profile");
    assert!(err.to_string().contains("unknown PROXIIMA_TOOL_PROFILE"));
}

/// Deployment policy always serves declared reads, including Owner
/// audience and resources, so a deny entry must fail at startup.
#[test]
fn a_denied_read_fails_closed() {
    let registered = registered_tool_ids().expect("registered ids");
    for read in [
        protocol_tool::CORE_SEARCH_MEMORIES,
        protocol_resource::MEMORY,
        protocol_resource::HOW_TO,
        protocol_tool::CORE_LIST_MEMBERS,
    ] {
        let err = resolve_served_surface(None, None, Some(read), &registered)
            .expect_err("a denied read is refused");
        let message = err.to_string();
        assert!(
            message.contains(PROXIIMA_TOOL_DENY) && message.contains(read),
            "{message}"
        );
    }
    assert!(
        registered
            .served_reads
            .contains(&key(protocol_tool::CORE_LIST_MEMBERS))
    );
}

#[test]
fn unknown_deny_entry_typo_fails_closed() {
    let registered_ids = registered(keys([protocol_tool::CORE_SEARCH_MEMORIES]));
    let err = resolve_served_surface(None, None, Some("core_memroy"), &registered_ids)
        .expect_err("typo'd deny entry must be rejected, not silently ignored");
    assert!(
        err.to_string().contains(PROXIIMA_TOOL_DENY),
        "message: {err}"
    );
    assert!(err.to_string().contains("core_memroy"), "message: {err}");
}

#[test]
fn unknown_allow_entry_typo_fails_closed() {
    let registered_ids = registered(keys([protocol_tool::CORE_SEARCH_MEMORIES]));
    let err = resolve_served_surface(
        Some(protocol_profile::MEMORY),
        Some("core_memroy"),
        None,
        &registered_ids,
    )
    .expect_err("typo'd allow entry must be rejected, not silently ignored");
    assert!(
        err.to_string().contains(PROXIIMA_TOOL_ALLOW),
        "message: {err}"
    );
    assert!(err.to_string().contains("core_memroy"), "message: {err}");
}

/// An entry that is no scope key never reaches the registry comparison:
/// it fails startup, naming the variable and the entry, as an unknown id
/// does. Neighbouring valid entries do not rescue it.
#[test]
fn an_entry_that_is_not_a_scope_key_fails_startup_naming_it() {
    let registered_ids = registered(keys([
        protocol_tool::CORE_SEARCH_MEMORIES,
        protocol_action::CORE_GOAL_SET,
    ]));
    for bad in [
        "a:b:c",
        "core_goal:",
        ":set",
        ":",
        "resource:",
        "core goal:set",
        "core/goal",
        "core_goal:set:extra",
        "core_goal:\u{a0}set",
    ] {
        for (allow, deny, variable) in [
            (
                Some(format!("core_search_memories, {bad}")),
                None,
                PROXIIMA_TOOL_ALLOW,
            ),
            (
                None,
                Some(format!("{bad},core_search_memories")),
                PROXIIMA_TOOL_DENY,
            ),
        ] {
            let err = resolve_served_surface(
                Some(protocol_profile::MEMORY),
                allow.as_deref(),
                deny.as_deref(),
                &registered_ids,
            )
            .expect_err("an entry that is no key must fail startup");
            let message = err.to_string();
            assert!(message.contains(variable), "{bad:?}: {message}");
            assert!(message.contains("invalid tool id"), "{bad:?}: {message}");
            assert!(message.contains(&format!("{bad:?}")), "{bad:?}: {message}");
        }
    }

    // The same entry, set in the environment, stops the app from building.
    let lookup =
        |name: &str| (name == PROXIIMA_TOOL_ALLOW).then(|| "core_memory_spaces,a:b:c".to_string());
    let Err(err) = build_app(config(), lookup) else {
        panic!("a malformed PROXIIMA_TOOL_ALLOW entry must fail startup");
    };
    assert!(err.to_string().contains("a:b:c"), "{err}");
}

#[test]
fn known_deny_entry_still_narrows_scope() {
    let registered_ids = registered(keys([
        protocol_tool::CORE_SEARCH_MEMORIES,
        protocol_tool::CORE_FORGET,
    ]));
    let scope = resolve_served_surface(
        None,
        None,
        Some(protocol_tool::CORE_FORGET),
        &registered_ids,
    )
    .expect("known deny entry is accepted");
    assert!(configured(
        &scope,
        &key(protocol_tool::CORE_SEARCH_MEMORIES)
    ));
    assert!(!configured(&scope, &key(protocol_tool::CORE_FORGET)));
}

/// Grouped write denials narrow invocation and listing. The member list is
/// its own tool, so denying the membership writes leaves that read served.
#[test]
fn grouped_action_deny_narrows_scope_and_advertisement() {
    let frozen = frozen_registry();
    let scope = resolve_served_surface(
        Some(protocol_profile::FULL),
        None,
        Some("core_membership:add_member,core_membership:remove_member,core_transfer:transfer_to_owner"),
        &registered_tool_ids().expect("registered ids"),
    )
    .expect("known grouped deny entries are accepted");

    let admitted = admitted(&frozen, &scope);
    let capabilities = proxiima_core::CapabilitySet {
        tool_scope: proxiima_core::ToolScope::All,
        served_surface: scope,
    };
    for tool in [protocol_tool::CORE_MEMBERSHIP, protocol_tool::CORE_TRANSFER] {
        let descriptor = frozen.mcp_tool(tool).expect("registered");
        assert!(!descriptor.advertised_by(&capabilities), "{tool} listing");
        for (action, _) in descriptor.actions() {
            assert!(
                !descriptor.action_advertised_by(&capabilities, action),
                "{tool}:{action} listing"
            );
            assert!(
                !admitted.contains(&format!("{tool}:{action}")),
                "{tool}:{action} admission"
            );
        }
    }
    let listed = frozen
        .mcp_tool(protocol_tool::CORE_LIST_MEMBERS)
        .expect("member list");
    assert!(listed.advertised_by(&capabilities));
    assert!(admitted.contains(protocol_tool::CORE_LIST_MEMBERS));
}

#[test]
fn partial_embedding_config_fails_closed() {
    for (configured_key, value, missing_key) in [
        (
            PROXIIMA_EMBED_BASE_URL,
            "https://embeddings.example/v1",
            PROXIIMA_EMBED_MODEL,
        ),
        (
            PROXIIMA_EMBED_MODEL,
            "hosted-embed",
            PROXIIMA_EMBED_BASE_URL,
        ),
        (PROXIIMA_EMBED_API_KEY, "secret", PROXIIMA_EMBED_BASE_URL),
        (PROXIIMA_EMBED_MATRYOSHKA, "false", PROXIIMA_EMBED_BASE_URL),
        (PROXIIMA_EMBED_DIM, "768", PROXIIMA_EMBED_BASE_URL),
        (
            PROXIIMA_EMBED_MAX_INPUT_CHARS,
            "4095",
            PROXIIMA_EMBED_BASE_URL,
        ),
        (
            PROXIIMA_EMBED_QUERY_INSTRUCTION,
            "Query:{query}",
            PROXIIMA_EMBED_BASE_URL,
        ),
    ] {
        let err = embedding_client_from_env(
            &|key: &str| (key == configured_key).then(|| value.to_string()),
            EmbeddingRuntimePolicy::default(),
        )
        .expect_err("partial embedding configuration must not degrade silently");
        assert!(
            err.to_string().contains(missing_key),
            "{configured_key}: {err}"
        );
    }
}

/// The second ranking starts where it is configured, and a part of its settings
/// stops the boot rather than leave it off unsaid.
#[test]
fn a_second_ranking_needs_its_endpoint_and_its_model() {
    let url = "http://127.0.0.1:1/v1";
    let build = |base: Option<&str>, model: Option<&str>, key: Option<&str>| {
        let named = [
            (PROXIIMA_RERANK_BASE_URL.name(), base),
            (PROXIIMA_RERANK_MODEL.name(), model),
            (PROXIIMA_RERANK_API_KEY.name(), key),
        ];
        reranker_from_env(&|asked: &str| {
            let (_, value) = named.iter().find(|(name, _)| *name == asked)?;
            value.map(str::to_owned)
        })
    };
    assert!(build(None, None, None).expect("none").is_none());
    for key in [None, Some("secret")] {
        assert!(build(Some(url), Some("m"), key).expect("both").is_some());
    }
    for (base, model, key) in [
        (Some(url), None, None),
        (None, Some("m"), None),
        (None, None, Some("secret")),
        (Some("http://rerank.example/v1"), Some("m"), None),
    ] {
        assert!(build(base, model, key).is_err(), "{base:?} {model:?}");
    }
}

/// The default instruction words every search query; `\n` is a newline,
/// and a template without the placeholder fails boot naming its
/// variable (#354).
#[test]
fn query_instructions_read_the_default() {
    let unset = query_instructions_from_env(&|_: &str| None).expect("unset configures");
    assert!(unset.is_empty());

    let default_only = query_instructions_from_env(&|key: &str| {
        (key == PROXIIMA_EMBED_QUERY_INSTRUCTION)
            .then(|| "Instruct: find the note\\nQuery:{query}".to_string())
    })
    .expect("default configures");
    assert_eq!(
        default_only.render("q", QueryTask::DEFAULT),
        "Instruct: find the note\nQuery:q"
    );

    let missing = query_instructions_from_env(&|key: &str| {
        (key == PROXIIMA_EMBED_QUERY_INSTRUCTION).then(|| "Instruct: no query".to_string())
    })
    .expect_err("a template without {query} must not configure");
    assert!(
        missing
            .to_string()
            .contains(PROXIIMA_EMBED_QUERY_INSTRUCTION),
        "{missing}"
    );
}

#[test]
fn embedding_input_cap_defaults_and_allows_override() {
    let configured = |max: Option<&'static str>| {
        move |key: &str| match key {
            PROXIIMA_EMBED_BASE_URL => Some("http://127.0.0.1:11434/v1".to_string()),
            PROXIIMA_EMBED_MODEL => Some("local-embed".to_string()),
            PROXIIMA_EMBED_MAX_INPUT_CHARS => max.map(str::to_string),
            _ => None,
        }
    };

    let default_client =
        embedding_client_from_env(&configured(None), EmbeddingRuntimePolicy::default())
            .expect("default cap configures")
            .expect("embedding client is configured");
    assert_eq!(
        default_client.caps().max_input_chars,
        NonZeroU32::new(16_384)
    );

    let override_client =
        embedding_client_from_env(&configured(Some("8192")), EmbeddingRuntimePolicy::default())
            .expect("explicit cap configures")
            .expect("embedding client is configured");
    assert_eq!(
        override_client.caps().max_input_chars,
        NonZeroU32::new(8192)
    );
}

/// A cap below the floor must stop the process, not be
/// clamped to something workable: the operator picked that number from
/// their model's context, and silently substituting another means the
/// running config is not the one they wrote.
#[test]
fn an_input_cap_below_the_floor_refuses_to_boot() {
    let too_low = proxiima_core::embedding::MIN_EMBED_INPUT_CAP_CHARS - 1;
    let err = embedding_client_from_env(
        &|key: &str| match key {
            PROXIIMA_EMBED_BASE_URL => Some("http://127.0.0.1:11434/v1".to_string()),
            PROXIIMA_EMBED_MODEL => Some("local-embed".to_string()),
            PROXIIMA_EMBED_MAX_INPUT_CHARS => Some(too_low.to_string()),
            _ => None,
        },
        EmbeddingRuntimePolicy::default(),
    )
    .expect_err("a cap under the floor must not build");
    assert!(
        err.to_string()
            .contains("a query with its instruction needs"),
        "{err}"
    );
}

/// Zero is the interesting rejection: as a number it parses, and as a cap
/// it refuses every input. The finite default remains active when this
/// variable is omitted.
#[test]
fn an_input_cap_must_be_a_positive_integer() {
    for raw in ["0", "-1", "lots", "16k", ""] {
        let lookup = |key: &str| (key == PROXIIMA_EMBED_MAX_INPUT_CHARS).then(|| raw.to_string());
        let parsed = parse_positive_u32_env(&lookup, &settings::PROXIIMA_EMBED_MAX_INPUT_CHARS);
        if raw.is_empty() {
            // An empty value is an unset value everywhere else here.
            assert!(matches!(parsed, Ok(None)), "empty must read as unset");
        } else {
            assert!(parsed.is_err(), "{raw:?} must not parse as a cap");
        }
    }
}

/// A plaintext endpoint off the local host would put the API key on the
/// wire, so the client must refuse to be built at all.
#[test]
fn remote_plaintext_endpoint_is_refused() {
    let err = embedding_client_from_env(
        &|key: &str| match key {
            PROXIIMA_EMBED_BASE_URL => Some("http://embeddings.example/v1".to_string()),
            PROXIIMA_EMBED_MODEL => Some("hosted-embed".to_string()),
            _ => None,
        },
        EmbeddingRuntimePolicy::default(),
    )
    .expect_err("remote plaintext must not build");
    assert!(err.to_string().contains("https"), "{err}");
}

/// `PROXIIMA_PLAINTEXT_HOSTS` widens plaintext to exactly the named hosts:
/// the sidecar is accepted, any other name stays refused, and a wildcard
/// or range stops boot whether or not embeddings are configured.
#[test]
fn plaintext_hosts_admit_only_the_named_embedding_host() {
    let env = |base: Option<&'static str>, hosts: Option<&'static str>| {
        move |key: &str| match key {
            PROXIIMA_EMBED_BASE_URL => base.map(str::to_string),
            PROXIIMA_EMBED_MODEL => base.map(|_| "local-embed".to_string()),
            "PROXIIMA_PLAINTEXT_HOSTS" => hosts.map(str::to_string),
            _ => None,
        }
    };
    let build = |base, hosts| {
        embedding_client_from_env(&env(base, hosts), EmbeddingRuntimePolicy::default())
    };

    let client = build(Some("http://gateway:9090/v1"), Some("gateway"))
        .expect("named host builds")
        .expect("embedding client is configured");
    drop(client);
    for (base, hosts) in [
        ("http://gateway:9090/v1", None),
        ("http://other:9090/v1", Some("gateway")),
    ] {
        let err = build(Some(base), hosts).expect_err("unnamed host refused");
        assert!(err.to_string().contains("https"), "{base} {hosts:?}: {err}");
    }
    for hosts in ["*", "*.internal", "10.0.0.0/8", "10.0.0.1"] {
        let err = build(None, Some(hosts)).expect_err("bad setting fails boot");
        assert!(
            err.to_string().contains("PROXIIMA_PLAINTEXT_HOSTS"),
            "{err}"
        );
    }
    assert!(
        build(None, Some("gateway"))
            .expect("no embeddings")
            .is_none()
    );
    assert!(build(None, None).expect("unset").is_none());
}

#[test]
fn matryoshka_flag_parses_and_rejects_garbage() {
    for (raw, expected) in [
        ("true", true),
        ("1", true),
        ("yes", true),
        ("on", true),
        ("false", false),
    ] {
        assert_eq!(
            parse_bool_env(
                &|key: &str| (key == PROXIIMA_EMBED_MATRYOSHKA).then(|| raw.to_string()),
                &settings::PROXIIMA_EMBED_MATRYOSHKA
            )
            .expect("parses"),
            Some(expected),
        );
    }
    assert_eq!(
        parse_bool_env(&|_: &str| None, &settings::PROXIIMA_EMBED_MATRYOSHKA)
            .expect("unset parses"),
        None,
    );
    assert!(
        parse_bool_env(
            &|key: &str| (key == PROXIIMA_EMBED_MATRYOSHKA).then(|| "maybe".to_string()),
            &settings::PROXIIMA_EMBED_MATRYOSHKA
        )
        .is_err()
    );
}

#[test]
fn maintenance_space_is_explicit_or_from_generic_env() {
    assert_eq!(
        maintenance_embedding_space(Some("flag-model".into()), &|key: &str| {
            (key == PROXIIMA_EMBED_MODEL).then(|| "env-model".into())
        })
        .map(|space| space.model_id().to_owned())
        .expect("explicit model wins"),
        "flag-model"
    );
    let space = maintenance_embedding_space(None, &|key: &str| match key {
        PROXIIMA_EMBED_MODEL => Some("env-model".into()),
        PROXIIMA_EMBED_DIM => Some("768".into()),
        _ => None,
    })
    .expect("generic env model is accepted");
    assert_eq!(
        space,
        proxiima_core::EmbeddingSpace::new(
            "env-model",
            proxiima_core::embedding::EmbeddingDim::D768
        )
    );
    let err = maintenance_embedding_space(None, &|_: &str| None)
        .expect_err("there is no provider-specific default");
    assert!(err.to_string().contains(PROXIIMA_EMBED_MODEL), "{err}");
    assert!(err.to_string().contains(PROXIIMA_EMBED_ROUTER_URL), "{err}");
}

#[test]
fn maintenance_target_accepts_router_and_refuses_mixed_model_settings() {
    let policy = EmbeddingRuntimePolicy::default();
    let router_env = |key: &str| match key {
        PROXIIMA_EMBED_ROUTER_URL => Some("https://gateway.example/v1".to_owned()),
        PROXIIMA_EMBED_API_KEY => Some("gateway-token".to_owned()),
        _ => None,
    };
    assert!(matches!(
        maintenance_embedding_target(None, &router_env, policy),
        Ok(MaintenanceEmbeddingTarget::Router(_))
    ));
    let mixed_flag = maintenance_embedding_target(Some("flag-model".into()), &router_env, policy)
        .map(|_| ())
        .expect_err("--model beside router URL");
    assert!(mixed_flag.to_string().contains("--model"), "{mixed_flag}");
    let mixed_env = maintenance_embedding_target(
        None,
        &|key: &str| match key {
            PROXIIMA_EMBED_ROUTER_URL => Some("https://gateway.example/v1".to_owned()),
            PROXIIMA_EMBED_MODEL => Some("env-model".to_owned()),
            _ => None,
        },
        policy,
    )
    .map(|_| ())
    .expect_err("PROXIIMA_EMBED_MODEL beside router URL");
    assert!(
        mixed_env.to_string().contains(PROXIIMA_EMBED_MODEL),
        "{mixed_env}"
    );
}

/// Spawn a loopback HTTP route gateway that checks `token` and answers
/// `routes` keyed by Owner UUID string, counting every incoming request.
async fn spawn_route_gateway(
    token: &'static str,
    routes: Vec<(String, &'static str)>,
) -> (
    std::net::SocketAddr,
    Arc<std::sync::atomic::AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let requests = Arc::new(AtomicUsize::new(0));
    let requests_srv = Arc::clone(&requests);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind router gateway");
    let addr = listener.local_addr().expect("gateway address");
    let expected_auth = format!("authorization: bearer {token}");
    let routes = Arc::new(routes);
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let requests = Arc::clone(&requests_srv);
            let routes = Arc::clone(&routes);
            let expected_auth = expected_auth.clone();
            tokio::spawn(async move {
                let mut buf = [0_u8; 4096];
                let Ok(read) = socket.read(&mut buf).await else {
                    return;
                };
                let req = String::from_utf8_lossy(&buf[..read]);
                requests.fetch_add(1, Ordering::SeqCst);
                let has_token = req
                    .lines()
                    .any(|line| line.eq_ignore_ascii_case(&expected_auth));
                let first_line = req.lines().next().unwrap_or_default();
                let (status, body) = if !has_token {
                    ("401 Unauthorized", r#"{"error":"unauthorized"}"#)
                } else if let Some((_, body)) = routes.iter().find(|(id, _)| {
                    first_line.starts_with(&format!("GET /v1/embeddings/route?owner={id} "))
                }) {
                    ("200 OK", *body)
                } else {
                    ("404 Not Found", r#"{"error":"unknown owner"}"#)
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    (addr, requests, server)
}

/// Seed one note into each Group of `owners`, written by an admin whose
/// membership is stored, as the commit reads it again.
async fn seed_owner_notes(
    admin: &sqlx::PgPool,
    runtime_url: &str,
    env: &[(&str, String)],
    owners: &[(proxiima::OwnerId, &str)],
) {
    let subject = proxiima::UserId::new(uuid::Uuid::now_v7());
    proxiima_storage_pg::test_fixtures::create_user(admin, subject)
        .await
        .expect("seed user");
    for &(owner, _) in owners {
        let group = owner.as_group();
        proxiima_storage_pg::test_fixtures::create_group(admin, group)
            .await
            .expect("seed group");
        proxiima_storage_pg::test_fixtures::add_member(
            admin,
            group,
            subject,
            proxiima_core::Relation::Admin,
        )
        .await
        .expect("seed membership");
    }
    let seeded = maintenance_app(runtime_url.to_owned(), pairs(env))
        .into_app()
        .build()
        .await
        .expect("seed boot");
    for &(owner, title) in owners {
        let authz = proxiima_core::test_fixtures::authenticated_context(
            proxiima::AuthzContext::for_subject_with_role(
                subject,
                [(owner, proxiima::Role::admin())],
                proxiima::AuthPath::HostBearer,
            ),
        )
        .narrowed_to_owner(owner)
        .expect("trusted owner");
        let note = proxiima_core::AgentNoteV1 {
            note_id: uuid::Uuid::now_v7(),
            title: title.into(),
            body: title.into(),
            tags: Vec::new(),
            idempotency_key: Some(title.into()),
        };
        seeded
            .host()
            .engine()
            .ingest_fact(&authz, proxiima::FactWrite::new(owner, "test/cli", &note))
            .await
            .expect("ingest fact");
    }
    seeded.shutdown().await;
}

/// `maintain-embeddings` in a router-only configuration reconciles each Owner's
/// `current` and `next` spaces under the embedding maintenance lease without
/// queueing jobs for spaces another Owner's route names.
#[tokio::test]
async fn maintain_embeddings_reconciles_each_owner_through_the_configured_router() {
    use std::sync::atomic::Ordering;

    let db = proxiima_pg_testkit::SplitRoleDb::create("proxiima_mcp_maintain_router", &[])
        .await
        .expect("PG required for tests");
    let admin = sqlx::PgPool::connect(&db.admin_url())
        .await
        .expect("admin pool");
    let base_env = command_env(db.platform_url());
    run_migrate(
        MigrateConfig {
            database_url: db.runtime_url().to_owned(),
        },
        pairs(&base_env),
    )
    .await
    .expect("migrate");

    let owner_a = proxiima::company_owner(uuid::Uuid::now_v7());
    let owner_b = proxiima::company_owner(uuid::Uuid::now_v7());
    seed_owner_notes(
        &admin,
        db.runtime_url(),
        &base_env,
        &[(owner_a, "alpha note"), (owner_b, "beta note")],
    )
    .await;

    let (addr, requests, server) = spawn_route_gateway(
        "router-cli-token",
        vec![
            (
                owner_a.into_inner().to_string(),
                r#"{"current":{"model_id":"m768","dim":768},"next":{"model_id":"m1024","dim":1024},"revision":1}"#,
            ),
            (
                owner_b.into_inner().to_string(),
                r#"{"current":{"model_id":"m1536","dim":1536},"next":null,"revision":1}"#,
            ),
        ],
    )
    .await;

    let mut router_env = base_env;
    router_env.extend([
        (PROXIIMA_EMBED_ROUTER_URL, format!("http://{addr}/v1")),
        (PROXIIMA_EMBED_API_KEY, "router-cli-token".to_owned()),
    ]);

    let maintain = || MaintainConfig {
        database_url: db.runtime_url().to_owned(),
        model: None,
        scope: ReconcileScope::MissingOnly,
        limit: None,
    };

    // While another pass holds the embedding maintenance lease, a router-backed
    // pass skips without consulting the gateway or enqueuing jobs.
    let holder = maintenance_app(db.runtime_url().to_owned(), pairs(&router_env))
        .connect_storage()
        .await
        .expect("holder storage");
    let lock = holder
        .try_embedding_maintenance_lock()
        .await
        .expect("acquire lease")
        .expect("lease available");
    run_maintain(maintain(), pairs(&router_env))
        .await
        .expect("contended pass skips cleanly");
    assert_eq!(requests.load(Ordering::SeqCst), 0);
    lock.release().await.expect("release lease");

    // With the lease free, maintain-embeddings reconciles each Owner through
    // its own routed spaces without --model or PROXIIMA_EMBED_MODEL.
    run_maintain(maintain(), pairs(&router_env))
        .await
        .expect("router-backed maintain-embeddings");

    let mut jobs: Vec<(uuid::Uuid, String, i16, String)> = sqlx::query_as(
        "SELECT owner_id, model_id, dim, status::text \
         FROM proxiima_core.embedding_jobs \
         ORDER BY owner_id, model_id, dim",
    )
    .fetch_all(&admin)
    .await
    .expect("embedding jobs");
    let mut expected = vec![
        (
            owner_a.into_inner(),
            "m768".into(),
            768_i16,
            "pending".into(),
        ),
        (
            owner_a.into_inner(),
            "m1024".into(),
            1024_i16,
            "pending".into(),
        ),
        (
            owner_b.into_inner(),
            "m1536".into(),
            1536_i16,
            "pending".into(),
        ),
    ];
    expected.sort();
    jobs.sort();
    assert_eq!(jobs, expected);

    server.abort();
    admin.close().await;
}

/// Spawn a loopback route gateway that notifies `entered` and waits on
/// `release` before sending `body` for every request.
async fn spawn_gated_route_gateway(
    body: &'static str,
) -> (
    std::net::SocketAddr,
    Arc<tokio::sync::Notify>,
    Arc<tokio::sync::Notify>,
    tokio::task::JoinHandle<()>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let entered_srv = Arc::clone(&entered);
    let release_srv = Arc::clone(&release);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind gated gateway");
    let addr = listener.local_addr().expect("gateway address");
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let entered = Arc::clone(&entered_srv);
            let release = Arc::clone(&release_srv);
            tokio::spawn(async move {
                let mut buf = [0_u8; 4096];
                let Ok(_) = socket.read(&mut buf).await else {
                    return;
                };
                entered.notify_one();
                release.notified().await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    (addr, entered, release, server)
}

/// If the first routed maintenance pass loses its lease while paused at the
/// route gateway and a second pass takes over, the first pass stops before
/// reclaiming stale claims or enqueuing jobs and leaves the new holder's lease
/// intact.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn maintain_embeddings_stops_before_writing_when_lease_transfers_during_route_lookup() {
    let db = proxiima_pg_testkit::SplitRoleDb::create("proxiima_mcp_maintain_lease_lost", &[])
        .await
        .expect("PG required for tests");
    let admin = sqlx::PgPool::connect(&db.admin_url())
        .await
        .expect("admin pool");
    let base_env = command_env(db.platform_url());
    run_migrate(
        MigrateConfig {
            database_url: db.runtime_url().to_owned(),
        },
        pairs(&base_env),
    )
    .await
    .expect("migrate");

    let owner = proxiima::company_owner(uuid::Uuid::now_v7());
    seed_owner_notes(
        &admin,
        db.runtime_url(),
        &base_env,
        &[(owner, "alpha note")],
    )
    .await;
    let entity_id: uuid::Uuid =
        sqlx::query_scalar("SELECT t FROM proxiima_core.live_memory WHERE owner_id = $1 LIMIT 1")
            .bind(owner.into_inner())
            .fetch_one(&admin)
            .await
            .expect("seeded memory");
    let stale_token = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO proxiima_core.embedding_jobs
             (entity_id, model_id, dim, owner_id, status, claim_token, claimed_at)
         VALUES ($1, 'm768', 768, $2, 'processing', $3, now() - interval '1 day')",
    )
    .bind(entity_id)
    .bind(owner.into_inner())
    .bind(stale_token)
    .execute(&admin)
    .await
    .expect("seed stale processing job");

    let (addr, entered, release, server) = spawn_gated_route_gateway(
        r#"{"current":{"model_id":"m768","dim":768},"next":{"model_id":"m1024","dim":1024},"revision":1}"#,
    )
    .await;
    let mut router_env = base_env;
    router_env.push((PROXIIMA_EMBED_ROUTER_URL, format!("http://{addr}/v1")));

    let pass1_url = db.runtime_url().to_owned();
    let pass1_env = router_env.clone();
    let pass1 = tokio::spawn(async move {
        run_maintain(
            MaintainConfig {
                database_url: pass1_url,
                model: None,
                scope: ReconcileScope::MissingOnly,
                limit: None,
            },
            pairs(&pass1_env),
        )
        .await
    });

    tokio::time::timeout(std::time::Duration::from_secs(15), entered.notified())
        .await
        .expect("pass 1 pauses at the route gateway");

    // Expire pass 1's lease and let pass 2 take ownership while pass 1 is held.
    sqlx::query(
        "UPDATE proxiima_core.maintenance_lease
            SET expires_at = clock_timestamp() - interval '1 second'
          WHERE name = 'embedding'",
    )
    .execute(&admin)
    .await
    .expect("expire pass 1 lease");
    let pass2_storage = maintenance_app(db.runtime_url().to_owned(), pairs(&router_env))
        .connect_storage()
        .await
        .expect("pass 2 storage");
    let pass2_lock = pass2_storage
        .try_embedding_maintenance_lock()
        .await
        .expect("pass 2 acquire")
        .expect("pass 2 takes over expired lease");

    release.notify_one();
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(15), pass1)
        .await
        .expect("pass 1 exits promptly")
        .expect("pass 1 join");
    assert!(
        matches!(outcome, Err(CliError::Runtime(ProxiimaError::Storage(_)))),
        "pass 1 must refuse after losing the lease: {outcome:?}"
    );

    // Neither the stale processing claim was reclaimed nor the next space enqueued.
    let jobs: Vec<(String, i16, String, Option<uuid::Uuid>)> = sqlx::query_as(
        "SELECT model_id, dim, status::text, claim_token
           FROM proxiima_core.embedding_jobs
          ORDER BY model_id, dim",
    )
    .fetch_all(&admin)
    .await
    .expect("embedding jobs");
    assert_eq!(
        jobs,
        vec![(
            "m768".into(),
            768_i16,
            "processing".into(),
            Some(stale_token)
        )],
        "pass 1 must not reclaim or enqueue after losing the lease"
    );
    pass2_lock
        .renew()
        .await
        .expect("pass 1 cleanup must leave pass 2's lease intact");
    pass2_lock.release().await.expect("release pass 2 lease");

    server.abort();
    admin.close().await;
}

/// The configured width is requested from the provider and must be a
/// width the store indexes; anything else is refused at boot, not at
/// the first insert.
#[test]
fn embed_dim_selects_a_lane_and_refuses_the_rest() {
    let with_dim = |dim: &'static str| {
        move |key: &str| match key {
            PROXIIMA_EMBED_MODEL => Some("hosted-embed".to_string()),
            PROXIIMA_EMBED_BASE_URL => Some("https://embeddings.example/v1".to_string()),
            PROXIIMA_EMBED_DIM => Some(dim.to_string()),
            _ => None,
        }
    };
    for (raw, width) in [("768", 768), ("3072", 3072)] {
        let client = embedding_client_from_env(&with_dim(raw), EmbeddingRuntimePolicy::default())
            .expect("a lane width is accepted")
            .expect("configured");
        assert_eq!(client.dim(), width);
    }
    for raw in ["512", "wide"] {
        let err = embedding_client_from_env(&with_dim(raw), EmbeddingRuntimePolicy::default())
            .expect_err("a width with no lane is refused");
        assert!(err.to_string().contains(PROXIIMA_EMBED_DIM), "{raw}: {err}");
    }
}

#[test]
fn embedding_provider_configuration_matches_ledger_vectors() {
    let vectors: serde_json::Value = serde_json::from_str(include_str!(
        "../../../crates/core/tests/ledger_vectors.json"
    ))
    .expect("parse ledger vectors");
    for row in vectors["Proxiima.Embeddings.providerConfig"]
        .as_array()
        .expect("provider configuration vectors")
    {
        let input = |index: usize| row["in"][index].as_bool().expect("setting presence");
        let lookup = |key: &str| {
            match key {
                PROXIIMA_EMBED_BASE_URL if input(0) => Some("https://example.invalid/v1"),
                PROXIIMA_EMBED_MODEL if input(1) => Some("test-model"),
                PROXIIMA_EMBED_MATRYOSHKA if input(2) => Some("true"),
                _ => None,
            }
            .map(str::to_owned)
        };
        let config = match embedding_client_from_env(&lookup, EmbeddingRuntimePolicy::default()) {
            Ok(None) => "disabled",
            Ok(Some(_)) => "enabled",
            Err(CliError::Runtime(ProxiimaError::Config(_))) => "refuse",
            Err(error) => panic!("unexpected error: {error}"),
        };
        assert_eq!(row["out"], config, "{row}");
    }
}

/// What the host routes through: the gateway, the single-model settings, or
/// a startup refusal.
fn route_source(lookup: &(impl EnvLookup + ?Sized)) -> &'static str {
    match embedding_router_from_env(lookup, EmbeddingRuntimePolicy::default()) {
        Ok(Some(router)) if format!("{router:?}").starts_with("EmbeddingRouterClient") => "router",
        Ok(Some(_) | None) => "settings",
        Err(CliError::Runtime(ProxiimaError::Config(_))) => "refuse",
        Err(error) => panic!("unexpected error: {error}"),
    }
}

#[test]
fn embedding_route_source_matches_ledger_vectors() {
    let vectors: serde_json::Value = serde_json::from_str(include_str!(
        "../../../crates/core/tests/ledger_vectors.json"
    ))
    .expect("parse ledger vectors");
    for row in vectors["Proxiima.Embeddings.routeSource"]
        .as_array()
        .expect("route source vectors")
    {
        let input = |index: usize| row["in"][index].as_bool().expect("setting presence");
        let lookup = |key: &str| {
            match key {
                PROXIIMA_EMBED_ROUTER_URL if input(0) => Some("https://gateway.example/v1"),
                PROXIIMA_EMBED_BASE_URL if input(1) => Some("https://example.invalid/v1"),
                PROXIIMA_EMBED_MODEL if input(1) => Some("test-model"),
                _ => None,
            }
            .map(str::to_owned)
        };
        assert_eq!(row["out"], route_source(&lookup), "{row}");
    }
}

/// A router URL beside any single-model setting stops boot naming the
/// setting; the API key and the timeout serve the router.
#[test]
fn a_router_url_refuses_every_single_model_setting() {
    for setting in SINGLE_MODEL_SETTINGS {
        let err = embedding_router_from_env(
            &|key: &str| match key {
                PROXIIMA_EMBED_ROUTER_URL => Some("https://gateway.example/v1".to_owned()),
                key if key == setting.name() => Some("1024".to_owned()),
                _ => None,
            },
            EmbeddingRuntimePolicy::default(),
        )
        .map(|_| ())
        .expect_err("a router URL with a single-model setting");
        assert!(err.to_string().contains(setting.name()), "{err}");
    }
    let keyed = |url: &'static str| {
        move |key: &str| match key {
            PROXIIMA_EMBED_ROUTER_URL => Some(url.to_owned()),
            PROXIIMA_EMBED_API_KEY => Some("gateway-token".to_owned()),
            _ => None,
        }
    };
    assert_eq!(route_source(&keyed("https://gateway.example/v1")), "router");
    let err = embedding_router_from_env(
        &keyed("http://gateway.example/v1"),
        EmbeddingRuntimePolicy::default(),
    )
    .map(|_| ())
    .expect_err("remote plaintext must not build");
    assert!(
        err.to_string().contains("PROXIIMA_PLAINTEXT_HOSTS"),
        "{err}"
    );
}
