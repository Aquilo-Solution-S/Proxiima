//! Postgres storage port impls.
//!
//! The verb logic lives under [`verbs`]; this module wires the
//! `PgStorage` struct, connection lifecycle, and migration runner,
//! then delegates each narrow storage port method to its per-verb
//! implementation.
#[cfg(any(test, feature = "testkit"))]
extern crate self as proxiima_storage_pg;

#[doc(hidden)]
pub use proxiima_core as core;

/// Expansion paths for the exported sidecar macros (`$crate::__private::sqlx`,
/// `uuid`, and the column-type crates), so a spiice invoking `pg_sidecar!`
/// through the `proxiima` facade needs none of them as a direct dependency.
#[doc(hidden)]
pub mod __private {
    pub use ::rust_decimal;
    pub use ::serde_json;
    pub use ::sqlx;
    pub use ::time;
    pub use ::uuid;
}

use proxiima_core::storage_ports::{StoragePorts, StoragePortsBuilder};
use proxiima_core::{Setting, StorageError};
use sqlx::{PgConnection, PgPool};
use std::sync::Arc;
pub use verbs::fact_embeddings::{
    EmbeddingReconcileOptions, EmbeddingReconcileOutcome, EmbeddingReconcileScope,
    publish_embedding_route_revisions,
};
pub use verbs::maintenance::{
    ColdPurgeRetryOptions, ColdPurgeRetryOutcome, MAX_FOREIGN_PURGE_STORES, MAX_STUCK_PURGE_DEBTS,
    ObjectPurgePassOutcome, StuckPurgeDebt,
};

use crate::error::{boot_fault, internal, migrate_fault};
use crate::pgvector::set_hnsw_search_sql;

#[doc(hidden)]
pub mod access;
mod baseline;
#[doc(hidden)]
pub mod definitions;
mod delegated_authority;
mod error;
mod holder_cap;
mod json_rows;
mod ledger_name;
mod lifecycle_scope;
mod maintenance_lease;
mod owner_scope;
mod owner_transaction;
#[cfg(test)]
mod pause_point;
#[doc(hidden)]
pub use error::map_err;
pub use error::{MAX_TRANSACTION_ATTEMPTS, is_transient_conflict};
pub mod integrity;
mod pg_enums;
pub use pg_enums::{PublicationDeliveryState, PublicationRecordState, PublicationStateParseError};
mod pgvector;
#[doc(hidden)]
pub mod pin_fields;
mod platform_scope;
mod pool_config;
mod ports;
pub mod projection;
mod rls_guard;
pub mod search_candidates;
mod session_admission;
pub mod settings;
pub mod sidecars;
mod store_wide;
pub mod vector_index;
pub use store_wide::STORE_WIDE_TABLES;
#[cfg(any(test, feature = "testkit"))]
pub mod test_fixtures;
mod tuning;
pub mod verbs;
mod write_wake;
/// A host's transaction for a complete group move, begun through
/// [`PgPlatformScope::begin_group_move`].
pub use access::PgGroupMoveTransaction;
/// Stable, discoverable re-export of the exported `OwnerAccessPort` adapter
/// (see [`access::PgOwnerAccessResolver`]) for embedding hosts.
pub use access::PgOwnerAccessResolver;
/// Authority facts protected through a caller-owned platform transaction.
pub use access::{
    AuthorityTargets, DirectGroupMembership, DirectUserMembership, GroupContainment,
    PgAuthorityGroup, PgAuthorityPerson, PgAuthoritySession, RegisteredOwner,
};
/// Membership and role probes on a caller's connection (see [`access::roles_for_subject`]):
/// what the resolver answers, for a host that already holds a transaction.
pub use access::{
    direct_group_relations, direct_group_relations_of, group_parent, group_parents, group_role,
    roles_for_subject,
};
/// Owner-registry and membership writes on a caller's platform transaction.
/// No authorization runs, the authorization hooks included: the host vouches
/// for these writes as for its own rows. No transaction control, scope setting or retry runs; the caller
/// retries its whole transaction. All effects follow from committed rows.
pub use access::{
    owner_columns::{
        MembershipAddOutcome, add_group_member_on_connection as add_group_member,
        bootstrap_group_admin_on_connection as bootstrap_group_admin,
        remove_group_member_on_connection as remove_group_member,
        remove_group_member_relation_on_connection as remove_group_member_relation,
        replace_group_member_relation_on_connection as replace_group_member_relation,
    },
    owner_registry::register_group,
};
pub use delegated_authority::PgDelegationStore;
/// A host's caps on what one person holds, the holdings they bound and the
/// account a group's memories count against (docs/host-integration.md, SQL
/// contract).
pub use holder_cap::{
    HolderCap, HolderHoldings, commit_with_holder_caps, empty_group, holder_holdings, holder_of,
    move_group, set_group_account, set_holder_cap, set_space_cap,
};
pub use ledger_name::{is_core_ledger, parse_ledger_name, parse_name_parts};
pub use owner_scope::begin_owner_transaction;
pub use owner_transaction::{
    HostOwnerTransactions, OwnerStatement, OwnerTransaction, owner_transaction,
};
pub use platform_scope::{PgPlatformScope, begin_migration_transaction};
pub use pool_config::PgPoolConfig;
pub use ports::{
    AgreedCommand, CommandRegistrationError, GoalHeadRecording, GoalHeadRefusal, GoalHeadStep,
    HostStateExportSink, HostStateHandler, HostStateTableWriter, PgCommandDispatcher,
    PgGoalHeadPort, PgGoalHeadRegistration, PgHostStateLifecyclePort, PgHostStateParticipant,
    PgHostStateSession, SubjectMemberships,
};
pub use rls_guard::assert_runtime_rls;
pub use session_admission::PgSessionAdmission;
pub use sidecars::{
    PgMigrationSchemas, PgSchemaEvolution, PgSidecarKey, PgSidecarRegistry,
    PgSidecarRegistryFrozen, core_pg_sidecars, register_core_pg_sidecars,
};
pub use tuning::{HnswIterativeScan, PgTuning};
/// A memory forget on a caller's platform transaction, by the same rules.
pub use verbs::forget::HostMemoryForget;
pub use verbs::ingest_receipt::ingest_receipt;
#[cfg(any(test, feature = "testkit"))]
#[doc(hidden)]
pub use verbs::owner_export::export_statement_sql_for_tests;
pub use verbs::owner_reads::{
    MemoryEmbedding, MemoryVersion, cited_objects_present, goal_readiness, lexical_languages,
    lock_memory_shared, memories_citing, memory_embeddings, memory_versions, series_versions,
};

/// Ledger namespace boundary between sequential core and dated spiice versions.
pub const CORE_MIGRATION_VERSION_CEILING: i64 =
    proxiima_core::ledger!(Proxiima.Migrations.coreVersionCeiling);

/// Whether a host permits ledger versions absent from its migration sources.
///
/// Forgiveness is an explicit deployment choice, for example while two
/// releases share a database. It never relaxes checksums or schema checks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MissingMigrationPolicy {
    /// Refuse any recorded version that no composed source ships.
    #[default]
    Reject,
    /// Permit recorded versions absent from the composed sources.
    Allow,
}

/// Where a store keeps its vectors; it decides which part of the core schema
/// the store installs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VectorStorage {
    /// In the store's own database, with the `vector` extension: the
    /// migration whose description starts with `pgvector` and the vector
    /// candidate functions apply.
    Local,
    /// In a host vector index ([`proxiima_core::storage_ports::VectorIndex`]): the store
    /// writes no vector row, and its database needs no `vector` extension.
    HostIndex,
}

impl VectorStorage {
    /// Whether a store of this kind applies `migration`. A migration whose
    /// file name starts `pgvector` belongs to [`Self::Local`] alone.
    #[must_use]
    pub fn applies(self, migration: &sqlx::migrate::Migration) -> bool {
        // Only the local vector lane installs pgvector, which it uses for vector storage.
        // `Proxiima.Migrations.appliesCoreMigration`
        match self {
            Self::Local => true,
            Self::HostIndex => !migration.description.starts_with("pgvector"),
        }
    }
}

/// One operation reported by the core schema planner.
#[derive(Debug, Clone)]
pub enum CoreSchemaAction {
    /// Apply an embedded `SQLx` migration.
    Migration(sqlx::migrate::Migration),
    /// Adopt a store whose core ledger is exactly the head of `release` into
    /// the baseline, in place and with its data.
    AdoptPreviousHead { release: String },
    /// Replace the mutable definitions bundle.
    Definitions { checksum: Vec<u8>, release: String },
}

/// Embedded core migration set under `crates/storage-pg/migrations/`: every
/// migration of every store kind, which is what the ledger is validated
/// against. [`core_migrator_for`] is the set a store applies.
///
/// `SQLx` ignores versions outside this source because composed host sources
/// can share its ledger. The migration facade validates their union; direct
/// backend migration runs validate the core ledger before applying anything.
#[must_use]
pub fn core_migrator() -> sqlx::migrate::Migrator {
    let mut migrator = sqlx::migrate!("./migrations");
    migrator.set_ignore_missing(true);
    migrator
}

/// The core migrations a store of this kind applies, in order.
#[must_use]
pub fn core_migrator_for(vectors: VectorStorage) -> sqlx::migrate::Migrator {
    let mut migrator = core_migrator();
    let applied: Vec<sqlx::migrate::Migration> = migrator
        .iter()
        .filter(|migration| vectors.applies(migration))
        .cloned()
        .collect();
    migrator.migrations = std::borrow::Cow::Owned(applied);
    migrator
}

struct CoreSchemaState {
    migrator: sqlx::migrate::Migrator,
    ledger: baseline::CoreLedger,
}

impl CoreSchemaState {
    async fn read(
        connection: &mut PgConnection,
        policy: MissingMigrationPolicy,
    ) -> Result<Self, StorageError> {
        let ledger_exists: bool =
            sqlx::query_scalar("SELECT to_regclass('public._sqlx_migrations') IS NOT NULL")
                .fetch_one(&mut *connection)
                .await
                .map_err(boot_fault)?;
        let rows: Vec<(i64, Vec<u8>, bool)> = if ledger_exists {
            sqlx::query_as(
                "SELECT version, checksum, success FROM public._sqlx_migrations
                  WHERE version <= $1 ORDER BY version",
            )
            .bind(CORE_MIGRATION_VERSION_CEILING)
            .fetch_all(&mut *connection)
            .await
            .map_err(boot_fault)?
        } else {
            Vec::new()
        };
        let migrator = core_migrator();
        let first_version = migrator
            .iter()
            .next()
            .expect("embedded core baseline")
            .version;
        let mut ledger = Vec::with_capacity(rows.len());
        for (version, checksum, success) in rows {
            if version >= first_version {
                if !success {
                    return Err(internal(
                        sqlx::migrate::MigrateError::Dirty(version).to_string(),
                    ));
                }
                if let Some(migration) = migrator
                    .iter()
                    .find(|migration| migration.version == version)
                {
                    if checksum.as_slice() != migration.checksum.as_ref() {
                        return Err(StorageError::Internal(format!(
                            "core migration {version} checksum differs from the embedded file; restore the matching migration file or reset a development database"
                        )));
                    }
                } else if policy == MissingMigrationPolicy::Reject {
                    return Err(StorageError::Internal(format!(
                        "database was migrated by a newer release: core version {version} is not embedded"
                    )));
                }
            }
            ledger.push(baseline::LedgerRow {
                version,
                checksum,
                success,
            });
        }
        let has_schema: bool = if ledger.iter().any(|row| row.version == first_version) {
            true
        } else {
            sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_namespace
                 WHERE starts_with(nspname, 'proxiima_') OR starts_with(nspname, $1))",
            )
            .bind(baseline::EARLIER_SCHEMA_PREFIX)
            .fetch_one(&mut *connection)
            .await
            .map_err(boot_fault)?
        };
        let ledger = baseline::classify(&ledger, has_schema, first_version)?;
        Ok(Self { migrator, ledger })
    }

    /// The core migrations a store of this kind still applies once its ledger
    /// is adopted, if it needs it.
    fn pending(&self, vectors: VectorStorage) -> impl Iterator<Item = &sqlx::migrate::Migration> {
        let recorded = self.ledger.recorded(&self.migrator);
        self.migrator.iter().filter(move |migration| {
            vectors.applies(migration) && !recorded.contains(&migration.version)
        })
    }
}

/// Report SQL migrations and definitions without changing the database.
///
/// The `policy` argument is `Allow` from the facade after composed host-ledger
/// and definitions validation, and `Reject` for direct storage runs.
///
/// # Errors
///
/// Refuses unsupported ledgers, changed migration checksums and, under
/// `Reject`, newer releases.
pub async fn pending_core_schema(
    connection: &mut PgConnection,
    policy: MissingMigrationPolicy,
    vectors: VectorStorage,
) -> Result<Vec<CoreSchemaAction>, StorageError> {
    let state = CoreSchemaState::read(connection, policy).await?;
    let mut actions = Vec::new();
    if let baseline::CoreLedger::PreviousHead(_) = state.ledger {
        actions.push(CoreSchemaAction::AdoptPreviousHead {
            release: baseline::PASS_THROUGH_RELEASE.to_owned(),
        });
    }
    actions.extend(
        state
            .pending(vectors)
            .cloned()
            .map(CoreSchemaAction::Migration),
    );
    if !definitions::current_matches_with_policy(connection, policy, vectors).await? {
        actions.push(CoreSchemaAction::Definitions {
            checksum: definitions::checksum_bytes(vectors),
            release: proxiima_core::RELEASE_VERSION.to_owned(),
        });
    }
    Ok(actions)
}

/// Run the core schema inside the caller's migration transaction, which holds
/// the migration lock: classify the core ledger, adopt a store at the previous
/// head into the baseline, apply the core migrations a store of this kind
/// applies, then its definitions.
///
/// # Errors
///
/// Refuses incompatible ledgers or definitions and propagates SQL failures.
pub async fn run_core_migrations(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    policy: MissingMigrationPolicy,
    vectors: VectorStorage,
) -> Result<(), StorageError> {
    let connection = transaction.as_mut();
    let state = CoreSchemaState::read(connection, policy).await?;
    if let baseline::CoreLedger::PreviousHead(head) = state.ledger {
        baseline::adopt(connection, head, &state.migrator).await?;
    }
    core_migrator_for(vectors)
        .run_direct(None, &mut *connection, false)
        .await
        .map_err(migrate_fault)?;
    definitions::apply(connection, policy, vectors).await
}

/// [`run_core_migrations`] under the migration lock it takes itself. The
/// transaction holds the lock until commit.
///
/// This is test support: a deployment migrates through the facade's migrate
/// step.
///
/// ```compile_fail,E0308
/// fn migrate(connection: &mut sqlx::PgConnection) {
///     let _ = proxiima_storage_pg::run_core_schema(
///         connection,
///         proxiima_storage_pg::MissingMigrationPolicy::Reject,
///         proxiima_storage_pg::VectorStorage::Local,
///     );
/// }
/// ```
///
/// # Errors
///
/// Refuses incompatible ledgers or definitions and propagates SQL failures.
#[cfg(any(test, feature = "testkit"))]
pub async fn run_core_schema(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    policy: MissingMigrationPolicy,
    vectors: VectorStorage,
) -> Result<(), StorageError> {
    const MIGRATION_LOCK_KEY: i64 = proxiima_core::ledger!(Proxiima.Migrations.lockKey);
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(MIGRATION_LOCK_KEY)
        .execute(transaction.as_mut())
        .await
        .map_err(boot_fault)?;
    run_core_migrations(transaction, policy, vectors).await
}

/// Check core ledger compatibility on the caller's connection and policy.
///
/// Issues only `SELECT`s, including inside a caller's read-only snapshot.
///
/// The `policy` argument is `Allow` from the facade after composed host-ledger
/// and definitions validation, and `Reject` for direct storage runs.
///
/// # Errors
///
/// Refuses unsupported ledgers, untracked schemas and changed migration
/// checksums. [`MissingMigrationPolicy::Reject`] also refuses unknown current
/// versions; the baseline and known checksums are mandatory under both
/// policies. A store at the previous head is accepted: a migration run adopts
/// it, and this check changes nothing.
pub async fn ensure_core_ledger_compatible_on_connection_with_policy(
    connection: &mut PgConnection,
    policy: MissingMigrationPolicy,
) -> Result<(), StorageError> {
    CoreSchemaState::read(connection, policy).await.map(|_| ())
}

/// Require every embedded core version and the current definitions checksum.
///
/// This is test support: a deployment validates through the facade, which
/// refuses a database its migrate step has not brought current.
///
/// # Errors
///
/// Refuses incompatible ledgers, missing migrations or definitions and, under
/// `Reject`, newer releases. Issues no migration DDL.
#[cfg(any(test, feature = "testkit"))]
pub async fn ensure_core_schema_current(
    pool: &PgPool,
    policy: MissingMigrationPolicy,
    vectors: VectorStorage,
) -> Result<(), StorageError> {
    let mut connection = pool.acquire().await.map_err(boot_fault)?.detach();
    let mut transaction = begin_migration_transaction(&mut connection).await?;
    let result = async {
        let state = CoreSchemaState::read(&mut transaction, policy).await?;
        if let baseline::CoreLedger::PreviousHead(_) = state.ledger {
            return Err(StorageError::MigrationRequired {
                details: format!(
                    "the core ledger is the head of {}; a migration run adopts it",
                    baseline::PASS_THROUGH_RELEASE
                ),
            });
        }
        let pending: Vec<i64> = state
            .pending(vectors)
            .map(|migration| migration.version)
            .collect();
        if !pending.is_empty() {
            return Err(StorageError::MigrationRequired {
                details: format!("core migrations {pending:?} are not applied"),
            });
        }
        if !definitions::current_matches_with_policy(&mut transaction, policy, vectors).await? {
            return Err(StorageError::MigrationRequired {
                details: "database core definitions are not current".to_owned(),
            });
        }
        Ok(())
    }
    .await;
    if result.is_ok() {
        transaction.commit().await.map_err(boot_fault)?;
    }
    result
}

fn parse_pgvector_version(version: &str) -> Option<(u32, u32, u32)> {
    let mut parts = version
        .split(|ch: char| !ch.is_ascii_digit())
        .filter(|part| !part.is_empty());
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

fn pgvector_version_is_supported(version: &str) -> bool {
    let Some(found) = parse_pgvector_version(version) else {
        return false;
    };
    found
        >= (
            pgvector::REQUIRED_PGVECTOR_MAJOR,
            pgvector::REQUIRED_PGVECTOR_MINOR,
            pgvector::REQUIRED_PGVECTOR_PATCH,
        )
}

/// Refuse at boot what would otherwise fail on every semantic search.
///
/// The probe runs `set_hnsw_search_sql(tuning)` — the production builder over
/// this deployment's own tuning — rather than a restated literal. A restated
/// one validates whichever mode was hard-coded, so a deployment running
/// `PROXIIMA_PG_HNSW_ITERATIVE_SCAN=strict_order` would boot on a preflight
/// that proved `relaxed_order` and never proved the mode it actually sends.
async fn ensure_pgvector_runtime_compatible(
    pool: &PgPool,
    tuning: &PgTuning,
) -> Result<(), StorageError> {
    let mut conn = pool.acquire().await.map_err(boot_fault)?;
    ensure_pgvector_runtime_compatible_on(&mut conn, tuning).await
}

/// [`ensure_pgvector_runtime_compatible`] on a connection the caller holds.
async fn ensure_pgvector_runtime_compatible_on(
    conn: &mut PgConnection,
    tuning: &PgTuning,
) -> Result<(), StorageError> {
    let Some(version) = sqlx::query_scalar::<_, String>(
        "SELECT extversion FROM pg_extension WHERE extname = 'vector'",
    )
    .fetch_optional(&mut *conn)
    .await
    .map_err(boot_fault)?
    else {
        return Err(StorageError::Unavailable(
            "pgvector extension is required".into(),
        ));
    };
    if !pgvector_version_is_supported(&version) {
        return Err(StorageError::Unavailable(format!(
            "pgvector >= {}.{}.{} is required for hnsw.iterative_scan; found {version}",
            pgvector::REQUIRED_PGVECTOR_MAJOR,
            pgvector::REQUIRED_PGVECTOR_MINOR,
            pgvector::REQUIRED_PGVECTOR_PATCH
        )));
    }

    let mut tx = sqlx::Connection::begin(&mut *conn)
        .await
        .map_err(|err| StorageError::Unavailable(format!("begin pgvector preflight: {err}")))?;
    sqlx::raw_sql(set_hnsw_search_sql(tuning))
        .execute(tx.as_mut())
        .await
        .map_err(|err| {
            StorageError::Unavailable(format!("pgvector HNSW search settings unavailable: {err}"))
        })?;
    tx.commit()
        .await
        .map_err(|err| StorageError::Unavailable(format!("commit pgvector preflight: {err}")))?;
    Ok(())
}

/// Spiice #0's surfaces resolved THROUGH A REGISTRY, which is the only way
/// they resolve correctly.
///
/// `OwnerSurfaces::from_surfaces` is a test seam, and says so on itself: it
/// classifies every surface against an EMPTY bespoke list, because a surface
/// handed over loose has no contract to have exempted it. Spiice #0's
/// surfaces are not loose — they belong to a contract with a bespoke list —
/// so classifying them that way gets the legs wrong, silently. `memory`
/// comes back `Keyed` instead of `Bespoke`, and `blob` and `content`
/// come back `Unreachable` instead of `Deduped`; the freeze-time validation
/// that a bespoke leg has a home never runs against them.
///
/// `for_registry` over a registry holding spiice #0 alone is the same call
/// a spiice makes over its own registry, and it is what `with_spiices`
/// does once a host widens the set.
fn spiice_0_surfaces() -> proxiima_core::owner_inverse::OwnerSurfaces {
    // A fresh registry holds spiice #0 and nothing else, and spiice #0 is a
    // `const` contract this crate compiles against. There is no input here
    // for a freeze to reject.
    let registry = proxiima_core::SpiiceRegistry::new()
        .try_freeze()
        .expect("spiice #0 alone freezes: it is the only contract in a fresh registry");
    proxiima_core::owner_inverse::OwnerSurfaces::for_registry(&registry)
}

#[derive(Clone)]
pub struct PgStorage {
    store_number: u16,
    pool: PgPool,
    /// Fixture setup/inspection only; runtime operations always use `pool`.
    #[cfg(feature = "testkit")]
    test_admin_pool: Option<PgPool>,
    platform_scope: PgPlatformScope,
    sidecars: PgSidecarRegistryFrozen,
    /// The declared surfaces, resolved into legs once.
    ///
    /// Defaults to spiice #0's, exactly as `sidecars` defaults to
    /// `core_pg_sidecars()`: a storage built without `with_spiices` still
    /// forgets the kernel's derived rows. `with_spiices` widens it to every
    /// registered spiice, and a spiice that declares its own
    /// `DeleteWithMemory` surface is reached only after that call — the
    /// same coverage contract `with_sidecars` states.
    ///
    /// Resolved by [`spiice_0_surfaces`], through a registry. Building it
    /// from a loose surface list is a different answer, not a cheaper one.
    surfaces: proxiima_core::owner_inverse::OwnerSurfaces,
    /// The spiice-declared lifecycle scopes, resolved into a fence key and a
    /// liveness probe once.
    ///
    /// Empty until `with_spiices`, and empty means REFUSE: an admission of a
    /// payload declaring a scope this storage has no declaration for cannot
    /// be fenced, and admitting it unfenced is the defect. A host that links
    /// a spiice with scopes and forgets `with_spiices` finds out on the
    /// first scoped write, not after an erase left rows behind.
    scopes: crate::access::scope_surfaces::ScopeSurfaces,
    search_projections: Vec<proxiima_core::verbs::schema::MemorySearchProjection>,
    embed_units: Vec<proxiima_core::verbs::schema::MemoryEmbedUnit>,
    non_embeddable_schemas: Vec<String>,
    tuning: PgTuning,
    embedding_runtime_policy: proxiima_core::EmbeddingRuntimePolicy,
    /// Where the chunk vectors live: [`Self::with_vector_index`].
    vectors: vector_index::StoreVectors,
    /// Lease duration (seconds) honored by ordinary debt drain for active
    /// publish intents and concurrent drain claims.
    vector_debt_lease_seconds: f64,
    /// Renewal interval for active publish intents and concurrent drain claims.
    vector_debt_renew_interval: std::time::Duration,
    cold: Arc<dyn proxiima_core::ColdObjectStore>,
    /// Optional host-state participant invoked on the write-session
    /// transaction. `None` keeps existing
    /// [`proxiima_core::engine::UnitOfWork`] Fact behavior with no extra
    /// configuration.
    host_state: Option<RegisteredHostStateParticipant>,
}

/// Migration-only connection. It has no serving authority and therefore does
/// not carry a platform scope; the host creates serving storage only after
/// migrations have committed and a platform role has been validated.
///
/// Serving storage cannot run schema migrations:
/// ```compile_fail
/// async fn migrate(storage: &proxiima_storage_pg::PgStorage) {
///     storage.run_migrations().await.unwrap();
/// }
/// ```
#[derive(Debug, Clone)]
pub struct PgMigrationStorage {
    pool: PgPool,
    tuning: PgTuning,
    vectors: VectorStorage,
    /// Told the Goal heads a schema evolution moves:
    /// [`Self::with_host_state_participant`].
    goal_heads: ports::goal_heads::PgGoalHeadRegistration,
}

#[cfg(any(test, feature = "testkit"))]
async fn run_migrations_on_pool(
    pool: &PgPool,
    tuning: &PgTuning,
    vectors: VectorStorage,
) -> Result<(), StorageError> {
    let mut conn = pool.acquire().await.map_err(boot_fault)?;
    // Schema migration disables the statement timeout for its session.
    sqlx::query("SET statement_timeout = 0")
        .execute(&mut *conn)
        .await
        .map_err(boot_fault)?;
    let migrated = async {
        let mut transaction = begin_migration_transaction(&mut conn).await?;
        run_core_schema(&mut transaction, MissingMigrationPolicy::Reject, vectors).await?;
        transaction.commit().await.map_err(boot_fault)
    }
    .await;
    conn.detach();
    migrated?;
    match vectors {
        VectorStorage::Local => ensure_pgvector_runtime_compatible(pool, tuning).await,
        VectorStorage::HostIndex => Ok(()),
    }
}

// `Proxiima.Identity.storeNumberLifecycle`.
fn validate_store_number(persisted: Option<i32>, configured: u16) -> Result<(), StorageError> {
    match persisted {
        Some(number) if number == i32::from(configured) => Ok(()),
        Some(number) => Err(StorageError::Unavailable(format!(
            "configured store number {configured} differs from persisted store number {number}"
        ))),
        None => Err(StorageError::MigrationRequired {
            details: "store has no persisted number".into(),
        }),
    }
}

#[cfg(test)]
mod store_number_tests {
    use super::validate_store_number;
    use proxiima_core::StorageError;

    #[test]
    fn store_number_validation_matches_ledger_vectors() {
        #[derive(serde::Deserialize)]
        struct Vector {
            #[serde(rename = "in")]
            inputs: [String; 2],
            out: String,
        }

        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../core/tests/ledger_vectors.json"))
                .expect("ledger vectors are valid JSON");
        let rows: Vec<Vector> =
            serde_json::from_value(vectors["Proxiima.Identity.storeNumberLifecycle"].clone())
                .expect("the ledger emits store number decisions");
        let configured = 3;
        let mut replayed = 0;
        for Vector { inputs, out } in rows {
            let [state, event] = inputs.each_ref().map(String::as_str);
            match event {
                "migrate" => continue, // The Postgres store identity test exercises persistence.
                "validate" => {}
                _ => panic!("unknown store number event {event}"),
            }
            let persisted = match state {
                "absent" => None,
                "matching" => Some(i32::from(configured)),
                "different" => Some(i32::from(configured) + 1),
                _ => panic!("unknown store number state {state}"),
            };
            let observed = match validate_store_number(persisted, configured) {
                Ok(()) => "useExisting",
                Err(StorageError::MigrationRequired { .. }) => "requireMigration",
                Err(StorageError::Unavailable(_)) => "refuseMismatch",
                Err(other) => panic!("unexpected validation error: {other}"),
            };
            // `Proxiima.Identity.storeNumberLifecycle`.
            assert_eq!(observed, out, "{inputs:?}");
            replayed += 1;
        }
        assert_eq!(replayed, 3);
    }
}

impl PgMigrationStorage {
    /// Connect the separately configured schema-management lane.
    ///
    /// # Errors
    /// Returns pool configuration or database connection errors. Migration
    /// authority is validated when the migration transaction starts.
    pub async fn connect_with_config(
        url: &str,
        pool_config: PgPoolConfig,
        tuning: PgTuning,
    ) -> Result<Self, StorageError> {
        let pool_config = pool_config.validate()?;
        let pool = pool_config
            .pool_options()
            .connect_with(pool_config.connect_options(url)?)
            .await
            .map_err(|error| StorageError::Unavailable(error.to_string()))?;
        sqlx::query("SELECT 1")
            .execute(&pool)
            .await
            .map_err(|error| StorageError::Unavailable(error.to_string()))?;
        Ok(Self {
            pool,
            tuning,
            vectors: VectorStorage::Local,
            goal_heads: ports::goal_heads::PgGoalHeadRegistration::default(),
        })
    }

    /// Capture the goal-head port of the host-state participant the serving
    /// storage registers ([`PgStorage::with_host_state_participant`]), with
    /// its declared tables, so a schema evolution asks it about every Goal
    /// head it moves on the migration transaction. A participant without
    /// one, or none, changes nothing.
    #[must_use]
    pub fn with_host_state_participant(
        mut self,
        participant: &dyn crate::PgHostStateParticipant,
    ) -> Self {
        self.goal_heads = ports::goal_heads::PgGoalHeadRegistration::capture(
            participant.goal_head_port(),
            proxiima_core::storage_ports::HostStateParticipantDescriptor::new(
                participant.participant_id(),
                participant.declared_tables(),
            ),
        );
        self
    }

    /// The goal-head registration a schema evolution asks, empty when none
    /// was captured.
    #[must_use]
    pub fn goal_heads(&self) -> PgGoalHeadRegistration {
        self.goal_heads.clone()
    }

    /// Where this store keeps its vectors.
    #[must_use]
    pub fn vector_storage(&self) -> VectorStorage {
        self.vectors
    }

    /// Install the schema of a store that keeps its vectors in `vectors`
    /// (default [`VectorStorage::Local`]). A host that gives its serving
    /// storage a vector index installs [`VectorStorage::HostIndex`] here, and
    /// the facade derives both from the same setting.
    #[must_use]
    pub fn with_vector_storage(mut self, vectors: VectorStorage) -> Self {
        self.vectors = vectors;
        self
    }

    /// Write this store's number on its first migration, or verify the number
    /// already persisted. Call after migrations and before serving connects.
    ///
    /// # Errors
    /// Refuses a number different from the database's immutable identity.
    pub async fn initialize_store_number(&self, store_number: u16) -> Result<(), StorageError> {
        let mut connection = self.pool.acquire().await.map_err(error::map_err)?;
        let mut tx = begin_migration_transaction(&mut connection).await?;
        // `Proxiima.Identity.storeNumberLifecycle`.
        sqlx::query(
            "INSERT INTO proxiima_core.store_identity (singleton, store_number) VALUES (true, $1) ON CONFLICT (singleton) DO NOTHING",
        )
        .bind(i32::from(store_number))
        .execute(tx.as_mut())
        .await
        .map_err(error::map_err)?;
        let persisted = sqlx::query_scalar(
            "SELECT store_number FROM proxiima_core.store_identity WHERE singleton",
        )
        .fetch_optional(tx.as_mut())
        .await
        .map_err(error::map_err)?;
        validate_store_number(persisted, store_number)?;
        tx.commit().await.map_err(error::map_err)
    }

    /// The migration runner's pool. Serving code cannot use this as a
    /// `PgStorage` without supplying a validated platform capability.
    #[cfg(any(feature = "backend-api", feature = "testkit"))]
    #[doc(hidden)]
    #[must_use]
    pub fn clone_pool_for_backend(&self) -> PgPool {
        self.pool.clone()
    }

    /// Run the core schema on this lane. This is test support: a deployment
    /// migrates through the facade's migrate step.
    ///
    /// # Errors
    ///
    /// Returns migration or database compatibility errors.
    #[cfg(any(test, feature = "testkit"))]
    pub async fn run_migrations(&self) -> Result<(), StorageError> {
        run_migrations_on_pool(&self.pool, &self.tuning, self.vectors).await
    }

    /// # Errors
    ///
    /// Returns an error when the installed pgvector cannot serve this deployment.
    pub async fn ensure_pgvector_compatible(&self) -> Result<(), StorageError> {
        match self.vectors {
            VectorStorage::Local => {
                ensure_pgvector_runtime_compatible(&self.pool, &self.tuning).await
            }
            VectorStorage::HostIndex => Ok(()),
        }
    }
}

/// Participant instance and the exact metadata snapshot captured when it
/// was registered. Dispatch never calls metadata getters again.
#[derive(Clone)]
pub(crate) struct RegisteredHostStateParticipant {
    pub(crate) participant: Arc<dyn crate::PgHostStateParticipant>,
    pub(crate) descriptor: proxiima_core::storage_ports::HostStateParticipantDescriptor,
    pub(crate) lifecycle: Option<RegisteredHostStateLifecycle>,
    pub(crate) goal_heads: ports::goal_heads::PgGoalHeadRegistration,
}

#[derive(Clone)]
pub(crate) struct RegisteredHostStateLifecycle {
    pub(crate) port: Arc<dyn crate::PgHostStateLifecyclePort>,
    pub(crate) descriptor: proxiima_core::storage_ports::HostStateParticipantDescriptor,
}

/// Opaque authority-free context for one production boot's physical memory
/// erasure path. It carries the entire registry-frozen surface set and the
/// lifecycle callback actually validated against that set at boot.
#[derive(Clone)]
pub struct PgHostStateEraseContext {
    pub(crate) surfaces: proxiima_core::owner_inverse::OwnerSurfaces,
    pub(crate) lifecycle: Option<RegisteredHostStateLifecycle>,
}

impl std::fmt::Debug for PgHostStateEraseContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PgHostStateEraseContext")
            .field(
                "host_lifecycle_tables",
                &self.surfaces.host_lifecycle_surfaces(),
            )
            .finish_non_exhaustive()
    }
}

impl PgHostStateEraseContext {
    /// Take the transaction's first erase locks: the tables a schema evolution
    /// locks, then `owner`'s embedding route revision lock shared, then
    /// `owner`'s exclusive fence (`Proxiima.SchemaEvolution.eraseFenceOrder`).
    /// An evolution holding the tables takes source Owners' route locks, so
    /// the erase holds none while it waits for them. Callers that perform spiice-owned
    /// queries or DML before delegating a physical erase must call this
    /// immediately after BEGIN and before any source/handle/target locks. The
    /// erase waits for a running schema evolution before it holds the fence;
    /// after that only `owner`'s writes wait. The rows a spiice table keeps
    /// for `owner` are the ones its surface names in `owner_column`.
    ///
    /// # Errors
    /// Returns a storage error when `PostgreSQL` cannot acquire a lock.
    pub async fn lock_before_physical_erase(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        owner: &proxiima_core::OwnerId,
    ) -> Result<(), StorageError> {
        crate::access::fences::lock_evolution_tables_tx(tx).await?;
        crate::verbs::fact_embeddings::hold_route_revision_tx(tx.as_mut(), owner).await?;
        crate::access::fences::lock_owner_fences_exclusive_tx(tx, std::slice::from_ref(owner))
            .await?;
        crate::holder_cap::hold_for_erase(tx.as_mut(), owner).await
    }

    /// Explicit fixture constructor for registries without lifecycle-owned
    /// tables. A registry that declares host lifecycle state must come from a
    /// real validated `PgStorage` boot, so tests cannot silently omit its
    /// callback.
    #[cfg(any(test, feature = "testkit"))]
    #[doc(hidden)]
    pub fn for_surfaces_for_tests(
        surfaces: proxiima_core::owner_inverse::OwnerSurfaces,
    ) -> Result<Self, StorageError> {
        if !surfaces.host_lifecycle_surfaces().is_empty() {
            return Err(StorageError::ConstraintViolation(
                "host lifecycle erase fixtures require a validated PgStorage registration".into(),
            ));
        }
        Ok(Self {
            surfaces,
            lifecycle: None,
        })
    }
}

// Callbacks bind the frozen participant and exactly its managed surfaces.
fn validate_host_lifecycle_registration(
    surfaces: &proxiima_core::owner_inverse::OwnerSurfaces,
    registered: Option<&RegisteredHostStateParticipant>,
) -> Result<(), StorageError> {
    use std::collections::BTreeSet;

    let expected = surfaces
        .host_lifecycle_surfaces()
        .iter()
        .map(|policy| policy.table)
        .collect::<BTreeSet<_>>();
    let Some(registered) = registered else {
        if expected.is_empty() {
            return Ok(());
        }
        return Err(StorageError::ConstraintViolation(
            "frozen host lifecycle surfaces have no registered participant".into(),
        ));
    };
    let Some(lifecycle) = registered.lifecycle.as_ref() else {
        if expected.is_empty() {
            return Ok(());
        }
        return Err(StorageError::ConstraintViolation(
            "frozen host lifecycle surfaces have no lifecycle callback port".into(),
        ));
    };
    if expected.is_empty() {
        return Err(StorageError::ConstraintViolation(
            "lifecycle callback port is registered but the frozen contracts declare no managed surfaces".into(),
        ));
    }
    if lifecycle.descriptor.participant_id() != registered.descriptor.participant_id() {
        return Err(StorageError::ConstraintViolation(
            "lifecycle callback participant id differs from the registered host participant".into(),
        ));
    }
    let lifecycle_tables = lifecycle
        .descriptor
        .tables()
        .iter()
        .copied()
        .collect::<BTreeSet<_>>();
    let registered_tables = registered
        .descriptor
        .tables()
        .iter()
        .copied()
        .collect::<BTreeSet<_>>();
    if registered_tables.len() != registered.descriptor.tables().len()
        || lifecycle_tables.len() != lifecycle.descriptor.tables().len()
        || lifecycle_tables != expected
        || !expected.is_subset(&registered_tables)
    {
        return Err(StorageError::ConstraintViolation(
            "registered lifecycle tables must uniquely match every frozen managed surface and be a subset of the host participant descriptor".into(),
        ));
    }
    Ok(())
}

fn validate_registered_state_tables(
    surfaces: &proxiima_core::owner_inverse::OwnerSurfaces,
    registered: Option<&RegisteredHostStateParticipant>,
) -> Result<(), StorageError> {
    let Some(registered) = registered else {
        return Ok(());
    };
    let declared = registered
        .descriptor
        .tables()
        .iter()
        .map(|table| table.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    if declared.len() != registered.descriptor.tables().len() {
        return Err(StorageError::ConstraintViolation(
            "registered host participant declares a state table more than once".into(),
        ));
    }
    if let Some(table) = declared
        .iter()
        .find(|table| !surfaces.is_declared_state_surface(table))
    {
        return Err(StorageError::ConstraintViolation(format!(
            "registered host participant table {table} is not declared in linked spiice state_surfaces"
        )));
    }
    Ok(())
}

impl std::fmt::Debug for PgStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PgStorage").finish_non_exhaustive()
    }
}

/// A held embedding-maintenance lease: no other embedding maintenance pass
/// starts on this database while its lease is live.
///
/// The lease is a row of `proxiima_core.maintenance_lease`, renewed in the
/// background while the guard lives. [`Self::release`] deletes it; dropping
/// the guard deletes it best effort, and a lease nobody renews expires after
/// a minute. Nothing about it is tied to one database session, so it holds
/// behind a transaction-mode pooler.
pub struct EmbeddingMaintenanceLock {
    lease: maintenance_lease::MaintenanceLease,
}

impl EmbeddingMaintenanceLock {
    /// Confirm the lease is still this pass's, extending it.
    ///
    /// # Errors
    ///
    /// [`StorageError::Unavailable`] when the lease expired and another
    /// pass may hold it; stop the pass.
    pub async fn renew(&self) -> Result<(), StorageError> {
        self.lease.renew().await
    }

    /// Delete the lease now, so the next pass need not wait for it to
    /// expire.
    ///
    /// # Errors
    ///
    /// Returns storage errors from the delete; the lease then expires.
    pub async fn release(self) -> Result<(), StorageError> {
        self.lease.release().await
    }
}

impl std::fmt::Debug for EmbeddingMaintenanceLock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EmbeddingMaintenanceLock")
            .finish_non_exhaustive()
    }
}

/// A held storage-maintenance lease: no other storage maintenance pass (the
/// object-purge drain and upload sweep, in process or from
/// `proxiima-mcp maintain-storage`) starts on this database while its lease is live.
/// Same lease design as [`EmbeddingMaintenanceLock`], under its own name, so
/// the two families may run concurrently.
pub struct StorageMaintenanceLock {
    lease: maintenance_lease::MaintenanceLease,
}

impl StorageMaintenanceLock {
    /// Confirm the lease is still this pass's, extending it.
    ///
    /// # Errors
    ///
    /// [`StorageError::Unavailable`] when the lease expired and another
    /// pass may hold it; stop the pass.
    pub async fn renew(&self) -> Result<(), StorageError> {
        self.lease.renew().await
    }

    /// Delete the lease now, so the next pass need not wait for it to
    /// expire.
    ///
    /// # Errors
    ///
    /// Returns storage errors from the delete; the lease then expires.
    pub async fn release(self) -> Result<(), StorageError> {
        self.lease.release().await
    }
}

impl std::fmt::Debug for StorageMaintenanceLock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorageMaintenanceLock")
            .finish_non_exhaustive()
    }
}

/// Parse an integer configuration variable, falling back to `default` when
/// unset. `0` is a legal value (it disables the corresponding bound wherever
/// one is expressed that way).
///
/// A malformed value is an error, not a silent fallback. Every other
/// configuration reader in the workspace already answers this way —
/// `RuntimeBuilder::apply_lookup` and `proxiima-blob-s3`'s `parse_u64_env`
/// both return a `Config` error — and a typo that silently reverts pool
/// tuning to the default is the kind of thing an operator discovers from a
/// latency graph weeks later rather than from the boot that caused it.
///
/// Generic over the integer type so the `u32` and `u64` readers are one
/// function rather than two identical ones differing only in which `FromStr`
/// runs. `crate::tuning` reads its own knobs through this one.
///
/// # Errors
///
/// Returns `StorageError::Unavailable` when the value is set but does not
/// parse as `T`.
fn env_int_or<T: std::str::FromStr>(
    lookup: &(impl proxiima_core::EnvLookup + ?Sized),
    setting: &Setting,
    default: T,
) -> Result<T, StorageError> {
    let Some(value) = setting.read_source(lookup) else {
        return Ok(default);
    };
    value
        .parse()
        .map_err(|_| StorageError::Unavailable(format!("invalid integer {setting}={value}")))
}

impl PgStorage {
    /// Open extra-table transactions for a caller and served owner, or install
    /// the corresponding tool service with [`HostOwnerTransactions::publish_to_tools`].
    #[must_use]
    pub fn owner_transactions_for_host(&self) -> HostOwnerTransactions {
        HostOwnerTransactions::new(self.pool.clone())
    }

    /// The memory forget a host runs on its own platform transaction, with
    /// this storage's sidecar registry and surfaces.
    #[must_use]
    pub fn memory_forget_for_host(&self) -> HostMemoryForget {
        HostMemoryForget::new(self.sidecars.clone(), self.surfaces.clone())
    }

    /// The immutable number validated against this database at boot.
    #[must_use]
    pub const fn store_number(&self) -> u16 {
        self.store_number
    }

    /// Connect using `url`, build a tuned pool, and verify
    /// connectivity by acquiring one connection.
    ///
    /// Pool and query tuning are read from the environment. Use
    /// [`Self::connect_with_config`] when configuration was already resolved.
    ///
    /// # Errors
    ///
    /// Returns `StorageError::Unavailable` on connection or
    /// query failure, or on a malformed tuning variable.
    pub async fn connect(
        url: &str,
        platform_scope: PgPlatformScope,
        store_number: u16,
    ) -> Result<Self, StorageError> {
        Self::connect_with_config(
            url,
            PgPoolConfig::from_env()?,
            PgTuning::from_env()?,
            platform_scope,
            store_number,
        )
        .await
    }

    /// Connect using `url` with tuning supplied by the caller.
    ///
    /// A measurement harness sets the fields it is ablating directly, so an
    /// arm never depends on mutating the process environment. The pool and
    /// timeout settings are still read from the process environment. Runtime
    /// hosts with an injected lookup should use [`Self::connect_with_config`].
    ///
    /// # Errors
    ///
    /// Returns `StorageError::Unavailable` on connection or
    /// query failure.
    pub async fn connect_with_tuning(
        url: &str,
        tuning: PgTuning,
        platform_scope: PgPlatformScope,
        store_number: u16,
    ) -> Result<Self, StorageError> {
        Self::connect_with_config(
            url,
            PgPoolConfig::from_env()?,
            tuning,
            platform_scope,
            store_number,
        )
        .await
    }

    /// Connect with fully resolved pool and query policy.
    ///
    /// This is the canonical host path: it never consults process environment.
    ///
    /// # Errors
    ///
    /// Returns `StorageError::Unavailable` on invalid policy, connection, or
    /// query failure, or when the installed pgvector is missing, below 0.8.0,
    /// or refuses this deployment's HNSW search settings. Refuses a runtime
    /// role that does not obey RLS on every schema `platform_scope` was
    /// validated over.
    pub async fn connect_with_config(
        url: &str,
        pool_config: PgPoolConfig,
        tuning: PgTuning,
        platform_scope: PgPlatformScope,
        store_number: u16,
    ) -> Result<Self, StorageError> {
        Self::connect_for_purpose(
            url,
            pool_config,
            tuning,
            platform_scope,
            store_number,
            vector_index::StoreVectors::Local,
            None,
        )
        .await
    }

    /// [`Self::connect_with_config`] for a store whose vectors live in `index`
    /// (#519): the store keeps each entity's head and calls the index as
    /// [`proxiima_core::storage_ports::VectorIndex`] describes. Its database
    /// needs no `vector` extension, so the pgvector preflight does not run.
    ///
    /// # Errors
    ///
    /// As [`Self::connect_with_config`], except for the pgvector checks.
    pub async fn connect_with_vector_index(
        url: &str,
        pool_config: PgPoolConfig,
        tuning: PgTuning,
        platform_scope: PgPlatformScope,
        store_number: u16,
        index: Arc<dyn proxiima_core::storage_ports::VectorIndex>,
    ) -> Result<Self, StorageError> {
        Self::connect_for_purpose(
            url,
            pool_config,
            tuning,
            platform_scope,
            store_number,
            vector_index::StoreVectors::Remote(index),
            None,
        )
        .await
    }

    /// A host's serving storage: [`Self::connect_with_vector_index`] when
    /// `index` is set, otherwise [`Self::connect_with_config`], with
    /// `admission` run on every connection the store's pool opens.
    ///
    /// # Errors
    ///
    /// As [`Self::connect_with_config`]; `PoolTimedOut` when `admission`
    /// refuses every connection boot dials to validate on.
    pub async fn connect_serving(
        url: &str,
        pool_config: PgPoolConfig,
        tuning: PgTuning,
        platform_scope: PgPlatformScope,
        store_number: u16,
        index: Option<Arc<dyn proxiima_core::storage_ports::VectorIndex>>,
        admission: Option<Arc<dyn PgSessionAdmission>>,
    ) -> Result<Self, StorageError> {
        Self::connect_for_purpose(
            url,
            pool_config,
            tuning,
            platform_scope,
            store_number,
            index.map_or(
                vector_index::StoreVectors::Local,
                vector_index::StoreVectors::Remote,
            ),
            admission,
        )
        .await
    }

    async fn connect_for_purpose(
        url: &str,
        pool_config: PgPoolConfig,
        tuning: PgTuning,
        platform_scope: PgPlatformScope,
        store_number: u16,
        vectors: vector_index::StoreVectors,
        admission: Option<Arc<dyn PgSessionAdmission>>,
    ) -> Result<Self, StorageError> {
        let pool_config = pool_config.validate()?;
        // Send the timeout as a startup option so it takes effect on every pooled connection.
        let connect_options = pool_config.connect_options(url)?;
        // Lazy, then one explicit acquire: boot validates on that one held
        // connection. An eager connect hands its first connection back in a
        // spawned task, and an acquire racing that return opens a second.
        // Acquiring per statement grew the pool toward its maximum during
        // validation, and on a server near `max_connections` each refused
        // connect was retried until the acquire timeout failed the boot.
        let pool = pool_config
            .serving_pool_options(admission)
            .connect_lazy_with(connect_options);
        let mut conn = pool
            .acquire()
            .await
            .map_err(|e| StorageError::Unavailable(e.to_string()))?;

        sqlx::query("SELECT 1")
            .execute(&mut *conn)
            .await
            .map_err(|e| StorageError::Unavailable(e.to_string()))?;

        // Serving storage exists only over a runtime role that obeys RLS on
        // composed and stored-spiice schemas and a pgvector that accepts this
        // deployment's search settings. The platform authority reads the
        // existing surface catalog; no caller supplies a second inventory.
        let (schemas, persisted) = platform_scope.boot_catalog().await?;
        let schema_refs: Vec<_> = schemas.iter().map(String::as_str).collect();
        // `Proxiima.DatabaseAuthority.servingAdmissionOrder`
        rls_guard::assert_runtime_rls_on(&mut conn, &rls_guard::PoolLogin::of(&pool), &schema_refs)
            .await?;
        if matches!(vectors, vector_index::StoreVectors::Local) {
            ensure_pgvector_runtime_compatible_on(&mut conn, &tuning).await?;
        }
        validate_store_number(persisted, store_number)?;

        let sidecars = core_pg_sidecars();
        sidecars.validate_natural_keys_on(&mut conn).await?;
        drop(conn);
        Ok(Self {
            store_number,
            pool,
            #[cfg(feature = "testkit")]
            test_admin_pool: None,
            platform_scope,
            sidecars,
            surfaces: spiice_0_surfaces(),
            scopes: crate::access::scope_surfaces::ScopeSurfaces::default(),
            search_projections: Vec::new(),
            embed_units: Vec::new(),
            non_embeddable_schemas: Vec::new(),
            tuning,
            embedding_runtime_policy: proxiima_core::EmbeddingRuntimePolicy::default(),
            vectors,
            vector_debt_lease_seconds: vector_index::DEBT_LEASE_SECONDS,
            vector_debt_renew_interval: vector_index::DEBT_LEASE_RENEW_INTERVAL,
            cold: Arc::new(verbs::forget::MemoryColdStore),
            host_state: None,
        })
    }

    /// Host-only platform capability for authority resolution and maintenance.
    #[must_use]
    pub fn platform_scope_for_host(&self) -> PgPlatformScope {
        self.platform_scope.clone()
    }

    pub(crate) async fn platform_transaction(
        &self,
    ) -> Result<sqlx::Transaction<'static, sqlx::Postgres>, StorageError> {
        self.platform_scope.begin().await
    }

    /// Fixed lifecycle algorithms need global referential evidence, but their
    /// selected owner still comes from a verified, sealed write permit.
    pub(crate) async fn owner_maintenance_transaction(
        &self,
        permit: &proxiima_core::storage_ports::OwnerWritePermit,
    ) -> Result<crate::platform_scope::RoleCheckedTransaction, StorageError> {
        crate::platform_scope::begin_owner_lifecycle_transaction(
            &self.pool,
            &self.platform_scope,
            permit,
        )
        .await
    }

    /// Register the host-state participant that runs on each write session's
    /// live transaction. Hosts that register none keep the existing
    /// [`proxiima_core::engine::UnitOfWork`] Fact path with no extra
    /// configuration.
    #[must_use]
    pub fn with_host_state_participant(
        mut self,
        participant: Arc<dyn crate::PgHostStateParticipant>,
    ) -> Self {
        let descriptor = proxiima_core::storage_ports::HostStateParticipantDescriptor::new(
            participant.participant_id(),
            participant.declared_tables(),
        );
        self.host_state = Some(RegisteredHostStateParticipant {
            goal_heads: ports::goal_heads::PgGoalHeadRegistration::capture(
                participant.goal_head_port(),
                descriptor,
            ),
            lifecycle: participant.lifecycle_port().map(|port| {
                let descriptor = proxiima_core::storage_ports::HostStateParticipantDescriptor::new(
                    port.participant_id(),
                    port.declared_tables(),
                );
                RegisteredHostStateLifecycle { port, descriptor }
            }),
            participant,
            descriptor,
        });
        self
    }

    /// The registered participant's goal-head registration, empty when it
    /// has no port or none is registered. A migration registry takes it
    /// ([`PgSidecarRegistryFrozen::with_goal_heads`]).
    #[must_use]
    pub fn goal_heads(&self) -> PgGoalHeadRegistration {
        self.host_state
            .as_ref()
            .map(|registered| registered.goal_heads.clone())
            .unwrap_or_default()
    }

    pub(crate) fn host_lifecycle_for_surfaces(
        &self,
        surfaces: &proxiima_core::owner_inverse::OwnerSurfaces,
    ) -> Result<Option<RegisteredHostStateLifecycle>, StorageError> {
        validate_host_lifecycle_registration(surfaces, self.host_state.as_ref())?;
        Ok(self
            .host_state
            .as_ref()
            .and_then(|registered| registered.lifecycle.clone()))
    }

    /// Where this store keeps its vectors.
    #[must_use]
    pub fn vector_storage(&self) -> VectorStorage {
        match self.vectors {
            vector_index::StoreVectors::Local => VectorStorage::Local,
            vector_index::StoreVectors::Remote(_) => VectorStorage::HostIndex,
        }
    }

    /// Replace the object store erase purges blob objects from (S3 in the
    /// host).
    #[must_use]
    pub fn with_cold(mut self, cold: Arc<dyn proxiima_core::ColdObjectStore>) -> Self {
        self.cold = cold;
        self
    }

    /// Test-only raw pool (the fixture admin pool when one is attached).
    /// Serving code that needs the pool uses `clone_pool_for_backend`.
    #[cfg(any(test, feature = "testkit"))]
    #[doc(hidden)]
    #[must_use]
    pub fn pool_for_tests(&self) -> &PgPool {
        #[cfg(feature = "testkit")]
        if let Some(pool) = &self.test_admin_pool {
            return pool;
        }
        &self.pool
    }

    /// Attach an independent fixture setup/inspection pool. Serving ports
    /// keep using the separately validated runtime connection.
    #[cfg(feature = "testkit")]
    #[doc(hidden)]
    #[must_use]
    pub fn with_admin_pool_for_tests(mut self, pool: PgPool) -> Self {
        self.test_admin_pool = Some(pool);
        self
    }

    #[cfg(any(feature = "backend-api", feature = "testkit"))]
    #[doc(hidden)]
    #[must_use]
    pub fn clone_pool_for_backend(&self) -> PgPool {
        self.pool.clone()
    }

    /// Test-only retracted-grounds query with explicit reverse-overlap cap and
    /// optional head-window size override so tests can verify exact parity
    /// between reverse overlap, forward fallback, and multi-window continuation
    /// over the same data.
    #[cfg(any(test, feature = "testkit"))]
    #[doc(hidden)]
    #[allow(clippy::missing_errors_doc, clippy::too_many_arguments)]
    pub async fn list_retracted_grounds_with_bounds_for_tests(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
        read_owners: &[proxiima_core::OwnerId],
        req: &proxiima_core::read_models::RetractedGroundsRequest,
        grounding: &[proxiima_core::read_models::GroundingSchemaSpec],
        schemas: &[proxiima_core::read_models::MemorySchemaSpec],
        reverse_cap: usize,
        window_cap: Option<usize>,
    ) -> Result<proxiima_core::read_models::RetractedGroundsPage, proxiima_core::StorageError> {
        let mut tx = crate::owner_scope::begin_owner_transaction(
            &self.pool,
            crate::owner_scope::require_owner_scope(owner_scope)?,
        )
        .await?;
        let result = async {
            verbs::query::list_retracted_grounds_with_bounds_on_connection(
                &mut tx,
                &self.sidecars,
                read_owners,
                req,
                grounding,
                schemas,
                &self.search_projections,
                reverse_cap,
                window_cap,
            )
            .await
        }
        .await;
        crate::owner_scope::finish_transaction(tx, result).await
    }

    #[must_use]
    pub fn sidecars(&self) -> &PgSidecarRegistryFrozen {
        &self.sidecars
    }

    /// The declared surfaces this storage resolves its legs from.
    ///
    /// Spiice #0's until [`Self::with_spiices`] widens it; see the field.
    #[must_use]
    pub fn surfaces(&self) -> &proxiima_core::owner_inverse::OwnerSurfaces {
        &self.surfaces
    }

    /// Capture the boot-frozen registry and its validated host lifecycle
    /// callback for a spiice that invokes the shared physical erase verb.
    ///
    /// # Errors
    /// Returns an error if the frozen host lifecycle declarations no longer
    /// match the participant and callback captured by this storage instance.
    pub fn host_state_erase_context(&self) -> Result<PgHostStateEraseContext, StorageError> {
        validate_host_lifecycle_registration(&self.surfaces, self.host_state.as_ref())?;
        Ok(PgHostStateEraseContext {
            surfaces: self.surfaces.clone(),
            lifecycle: self
                .host_state
                .as_ref()
                .and_then(|registered| registered.lifecycle.clone()),
        })
    }

    /// Replace the entire sidecar registry.
    ///
    /// The caller must include the core sidecars. The boot/facade path
    /// enforces sidecar coverage with `freeze_against`; tests may pass
    /// deliberate partial registries.
    ///
    /// # Errors
    /// Refuses key columns whose actual SQL type, nullability or equality
    /// disagrees with their typed declaration.
    pub async fn with_sidecars(
        mut self,
        sidecars: PgSidecarRegistryFrozen,
    ) -> Result<Self, StorageError> {
        let mut connection = self
            .pool
            .acquire()
            .await
            .map_err(|error| StorageError::Unavailable(error.to_string()))?;
        sidecars.validate_natural_keys_on(&mut connection).await?;
        drop(connection);
        self.sidecars = sidecars;
        Ok(self)
    }

    /// Install everything the frozen spiices tell storage about payload
    /// text: the search projections the read path ranks on, and the embed
    /// units the drain reads.
    ///
    /// One setter rather than two on purpose. Installing the projections
    /// without the embed units is neither a compile error nor a test
    /// failure, because a schema with no embed unit is indistinguishable
    /// from a schema that declares no embedding: the drain drops the job and
    /// a fixture waits forever for a provider call that never comes. Taking
    /// the registry makes the half-configured state unconstructible.
    #[must_use]
    pub fn with_spiices(mut self, registry: &proxiima_core::SpiiceRegistryFrozen) -> Self {
        self.search_projections = registry.search_projections().to_vec();
        self.embed_units = registry.embed_units().to_vec();
        self.non_embeddable_schemas = registry.non_embeddable_schema_ids().to_vec();
        self.surfaces = proxiima_core::owner_inverse::OwnerSurfaces::for_registry(registry);
        self.scopes = crate::access::scope_surfaces::ScopeSurfaces::for_registry(registry);
        self
    }

    /// Fallible spiice installation used by production boot. It validates
    /// lifecycle policy coverage against the participant and callback port
    /// captured at registration, before these surfaces can reach an engine.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::ConstraintViolation`] when lifecycle policies
    /// overlap generic inverses, lack a registered callback, or disagree with
    /// the captured participant/callback descriptors.
    pub fn try_with_spiices(
        mut self,
        registry: &proxiima_core::SpiiceRegistryFrozen,
    ) -> Result<Self, StorageError> {
        let surfaces = proxiima_core::owner_inverse::OwnerSurfaces::try_for_registry(registry)
            .map_err(|error| StorageError::ConstraintViolation(error.to_string()))?;
        validate_host_lifecycle_registration(&surfaces, self.host_state.as_ref())?;
        validate_registered_state_tables(&surfaces, self.host_state.as_ref())?;
        self.search_projections = registry.search_projections().to_vec();
        self.embed_units = registry.embed_units().to_vec();
        self.non_embeddable_schemas = registry.non_embeddable_schema_ids().to_vec();
        self.surfaces = surfaces;
        self.scopes = crate::access::scope_surfaces::ScopeSurfaces::for_registry(registry);
        Ok(self)
    }

    /// The resolved lifecycle-scope declarations this storage fences on.
    #[must_use]
    pub fn scopes(&self) -> &crate::access::scope_surfaces::ScopeSurfaces {
        &self.scopes
    }

    /// Apply the host's validated embedding runtime policy to every storage
    /// reclaim and stale-observability path.
    #[must_use]
    pub fn with_embedding_runtime_policy(
        mut self,
        policy: proxiima_core::EmbeddingRuntimePolicy,
    ) -> Self {
        self.embedding_runtime_policy = policy;
        self
    }

    /// The embedding runtime policy this storage reclaims and reports by.
    #[must_use]
    pub const fn embedding_runtime_policy(&self) -> proxiima_core::EmbeddingRuntimePolicy {
        self.embedding_runtime_policy
    }

    #[must_use]
    pub fn storage_ports(self: Arc<Self>) -> StoragePorts {
        self.storage_ports_builder().build()
    }

    /// [`Self::storage_ports`] before `build`, so a host can add the
    /// optional ports storage does not implement (`owner_drop_proof`).
    #[must_use]
    pub fn storage_ports_builder(self: Arc<Self>) -> StoragePortsBuilder {
        StoragePorts::builder()
            .fact_ingest(self.clone())
            .memory_authoring(self.clone())
            .memory_read(self.clone())
            .memory_inspect(self.clone())
            .embedding_text(self.clone())
            .embedding_write(self.clone())
            .embedding_job(self.clone())
            .embedding_maintenance(self.clone())
            .goal_write(self.clone())
            .goal_read(self.clone())
            .goal_collaboration(self.clone())
            .citation(self.clone())
            .owner_access_read(self.clone())
            .owner_membership_admin(self.clone())
            .owner_transfer(self.clone())
            .source_cursor(self.clone())
            .retention(self.clone())
            .search_continuation(self.clone())
            .owner_erase(self.clone())
            .write_session(self)
    }

    /// Global enqueue-only embedding reconciliation.
    ///
    /// # Errors
    ///
    /// Returns storage errors from the reconciliation query.
    pub async fn reconcile_embeddings(
        &self,
        options: EmbeddingReconcileOptions<'_>,
    ) -> Result<EmbeddingReconcileOutcome, StorageError> {
        verbs::fact_embeddings::reconcile_embeddings_with_platform(
            &self.pool,
            &self.platform_scope,
            options,
            self.embedding_runtime_policy.stale_claim_timeout_seconds(),
        )
        .await
    }

    /// Single-space enqueue-only embedding reconciliation fenced by `lock`
    /// inside every reclaim and enqueue transaction, matching
    /// [`Self::reconcile_embeddings_with_router`].
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Unavailable`] if `lock` is lost before or
    /// during reconciliation, or storage errors from the reconciliation query.
    pub async fn reconcile_embeddings_with_lock(
        &self,
        options: EmbeddingReconcileOptions<'_>,
        lock: &EmbeddingMaintenanceLock,
    ) -> Result<EmbeddingReconcileOutcome, StorageError> {
        verbs::fact_embeddings::reconcile_embeddings_with_lease(
            &self.pool,
            &self.platform_scope,
            options,
            self.embedding_runtime_policy.stale_claim_timeout_seconds(),
            &lock.lease,
        )
        .await
    }

    /// Global enqueue-only embedding reconciliation across every Owner's
    /// configured write spaces (`current` then `next`) from `router`,
    /// verifying `lock` before each owner page and inside every reclaim and
    /// enqueue transaction.
    ///
    /// Owners whose route lookup fails, or whose route still lags their
    /// durable minimum route revision after a fresh lookup, are logged and
    /// skipped (`Proxiima.Embeddings.routeFailure`).
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Unavailable`] if `lock` is lost before or
    /// during reconciliation, or storage errors from owner paging or
    /// reconciliation.
    pub async fn reconcile_embeddings_with_router(
        &self,
        router: &dyn proxiima_core::embedding::EmbeddingRouter,
        scope: EmbeddingReconcileScope,
        limit: Option<i64>,
        non_embeddable_schemas: &[String],
        lock: &EmbeddingMaintenanceLock,
    ) -> Result<EmbeddingReconcileOutcome, StorageError> {
        // The minimum route revision of each Owner of the page being routed,
        // read with the page. A first lookup takes its Owner's entry; a
        // lookup again after a stale refusal finds none and reads the minimum
        // afresh.
        let floors = std::sync::Mutex::new(std::collections::HashMap::new());
        let outcome = proxiima_core::engine::reconcile_routed_owners(
            limit,
            |after, page_limit| {
                let floors = &floors;
                async move {
                    lock.renew().await?;
                    let page = verbs::fact_embeddings::embedding_owner_page(
                        &self.pool,
                        &self.platform_scope,
                        after,
                        page_limit,
                    )
                    .await?;
                    let page_floors = verbs::fact_embeddings::embedding_route_min_revisions(
                        &self.pool,
                        &self.platform_scope,
                        &page,
                    )
                    .await?;
                    *floors
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = page
                        .iter()
                        .map(|owner| (*owner, page_floors.get(owner).copied()))
                        .collect();
                    Ok(page)
                }
            },
            |owner| {
                let floor = floors
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&owner);
                async move {
                    let floor = match floor {
                        Some(floor) => floor,
                        None => verbs::fact_embeddings::embedding_route_min_revisions(
                            &self.pool,
                            &self.platform_scope,
                            std::slice::from_ref(&owner),
                        )
                        .await
                        .map_err(|err| {
                            proxiima_core::embedding::EmbeddingRouteError::new(err.to_string())
                        })?
                        .get(&owner)
                        .copied(),
                    };
                    router.route_at_floor(&owner, floor).await
                }
            },
            |space, route_revision, owners, budget| async move {
                verbs::fact_embeddings::reconcile_embeddings_with_lease(
                    &self.pool,
                    &self.platform_scope,
                    EmbeddingReconcileOptions {
                        space: &space,
                        owners: Some(&owners),
                        scope,
                        limit: Some(budget),
                        route_revision,
                        non_embeddable_schemas,
                    },
                    self.embedding_runtime_policy.stale_claim_timeout_seconds(),
                    &lock.lease,
                )
                .await
            },
        )
        .await?;
        // An Owner refused as unavailable is skipped, which a lost lease also
        // looks like: the pass reports the lease it no longer holds.
        lock.renew().await?;
        Ok(outcome)
    }

    /// Delete embedding infrastructure rows whose source entity no longer
    /// exists (crash residue); with a host vector index, also compare the
    /// index with the heads and repair what differs. Operator surface for the maintenance CLI,
    /// like [`Self::reconcile_embeddings`]; in-engine callers go through
    /// `Engine::sweep_orphan_embedding_rows`, which gates on operator
    /// authority — here, holding the database credentials is that authority.
    ///
    /// # Errors
    ///
    /// Returns storage errors from the sweep transaction.
    pub async fn sweep_orphan_embedding_rows(
        &self,
    ) -> Result<proxiima_core::EmbeddingOrphanSweepOutcome, StorageError> {
        let mut outcome =
            verbs::fact_embeddings::sweep_orphan_embedding_rows(&self.pool, &self.platform_scope)
                .await?;
        match &self.vectors {
            vector_index::StoreVectors::Local => {}
            vector_index::StoreVectors::Remote(index) => {
                let swept =
                    vector_index::sweep_index(&self.pool, &self.platform_scope, index.as_ref())
                        .await?;
                outcome.embeddings_deleted += swept.entries_deleted;
                outcome.heads_deleted += swept.heads_deleted;
            }
        }
        Ok(outcome)
    }

    /// [`Self::sweep_orphan_embedding_rows`] fenced by `lock` inside the
    /// database orphan-sweep transaction, before each remote vector-index
    /// sweep page, and inside each remote repair transaction.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Unavailable`] if `lock` is lost before or
    /// during the sweep, or storage errors from the sweep transaction.
    pub async fn sweep_orphan_embedding_rows_with_lock(
        &self,
        lock: &EmbeddingMaintenanceLock,
    ) -> Result<proxiima_core::EmbeddingOrphanSweepOutcome, StorageError> {
        let mut outcome = verbs::fact_embeddings::sweep_orphan_embedding_rows_with_lease(
            &self.pool,
            &self.platform_scope,
            Some(&lock.lease),
        )
        .await?;
        match &self.vectors {
            vector_index::StoreVectors::Local => {}
            vector_index::StoreVectors::Remote(index) => {
                let swept = vector_index::sweep_index_bounded_with_lease(
                    &self.pool,
                    &self.platform_scope,
                    index.as_ref(),
                    None,
                    None,
                    Some(&lock.lease),
                )
                .await?;
                outcome.embeddings_deleted += swept.entries_deleted;
                outcome.heads_deleted += swept.heads_deleted;
            }
        }
        Ok(outcome)
    }

    /// Override the host vector-index publish/drain lease and renewal cadence
    /// for deterministic timing tests.
    #[cfg(any(test, feature = "testkit"))]
    #[doc(hidden)]
    #[must_use]
    pub fn with_vector_debt_lease_for_tests(
        mut self,
        lease: std::time::Duration,
        renew_interval: std::time::Duration,
    ) -> Self {
        self.vector_debt_lease_seconds = lease.as_secs_f64();
        self.vector_debt_renew_interval = renew_interval;
        self
    }

    /// Drain up to `limit` payable host vector-index debt rows, returning how
    /// many were settled (`0` when no payable debt remains or on a local-vector
    /// store). Operator surface for cutover and maintenance loops, like
    /// [`Self::sweep_vector_index_slice`].
    ///
    /// # Errors
    ///
    /// Returns storage or host vector-index errors from claiming, applying, or
    /// finalizing the debt batch.
    pub async fn drain_vector_index_debt(&self, limit: i64) -> Result<u64, StorageError> {
        vector_index::drain_debt_with_lease(
            &self.pool,
            &self.platform_scope,
            &self.vectors,
            limit,
            self.vector_debt_lease_seconds,
            self.vector_debt_renew_interval,
        )
        .await
    }

    /// Compare up to `max_pages` keyset pages of the host vector index against
    /// `embedding_heads`, starting strictly after `after`, and repair any
    /// differences. Returns `next: Some(cursor)` when more pages remain so a
    /// host can amortize full-store repair across maintenance ticks without
    /// holding a lease for an entire store pass. A local-vector store returns an
    /// empty outcome with `next: None`.
    ///
    /// Passing `max_pages == 0` performs no work and echoes `after` as `next`
    /// without indicating exhaustion; callers driving a paginated sweep should
    /// pass `max_pages >= 1`.
    ///
    /// # Errors
    ///
    /// Returns storage errors from reading heads, querying the index, or
    /// applying repairs.
    pub async fn sweep_vector_index_slice(
        &self,
        after: Option<&proxiima_core::storage_ports::VectorKey>,
        max_pages: u32,
    ) -> Result<proxiima_core::storage_ports::VectorIndexSweepOutcome, StorageError> {
        match &self.vectors {
            vector_index::StoreVectors::Local => {
                Ok(proxiima_core::storage_ports::VectorIndexSweepOutcome::default())
            }
            vector_index::StoreVectors::Remote(index) => {
                vector_index::sweep_index_bounded(
                    &self.pool,
                    &self.platform_scope,
                    index.as_ref(),
                    after,
                    Some(max_pages),
                )
                .await
            }
        }
    }

    /// Owner-agnostic embedding ANN health signals (backlog, orphan counts,
    /// recall canary). Operator surface for the maintenance CLI; see
    /// [`Self::sweep_orphan_embedding_rows`] for the authority note.
    ///
    /// # Errors
    ///
    /// Returns storage errors from the observability reads.
    pub async fn embedding_ann_observability(
        &self,
    ) -> Result<proxiima_core::EmbeddingAnnObservability, StorageError> {
        verbs::fact_embeddings::embedding_ann_observability(
            &self.pool,
            &self.platform_scope,
            self.embedding_runtime_policy.stale_claim_timeout_seconds(),
            self.vector_storage(),
        )
        .await
    }

    /// The embedding job counts alone: the `backlog` of
    /// [`Self::embedding_ann_observability`] from one cheap statement that
    /// runs no orphan scan.
    ///
    /// # Errors
    ///
    /// Returns storage errors from the count read.
    pub async fn embedding_job_backlog(
        &self,
    ) -> Result<proxiima_core::EmbeddingJobBacklog, StorageError> {
        verbs::fact_embeddings::embedding_job_backlog(&self.pool, &self.platform_scope).await
    }

    /// Try to take the embedding-maintenance lease.
    ///
    /// Returns `None` when another embedding maintenance pass holds a live
    /// lease, so overlapping cron fires skip instead of double-scanning.
    ///
    /// # Errors
    ///
    /// Returns storage errors from the lease transaction.
    pub async fn try_embedding_maintenance_lock(
        &self,
    ) -> Result<Option<EmbeddingMaintenanceLock>, StorageError> {
        Ok(maintenance_lease::MaintenanceLease::try_acquire(
            &self.platform_scope,
            maintenance_lease::LeaseName::Embedding,
        )
        .await?
        .map(|lease| EmbeddingMaintenanceLock { lease }))
    }

    /// Try to take the storage-maintenance lease.
    ///
    /// Same contract as [`Self::try_embedding_maintenance_lock`], under its
    /// own name: `None` means another storage maintenance pass holds a live
    /// lease and this run should skip.
    ///
    /// # Errors
    ///
    /// Returns storage errors from the lease transaction.
    pub async fn try_storage_maintenance_lock(
        &self,
    ) -> Result<Option<StorageMaintenanceLock>, StorageError> {
        Ok(maintenance_lease::MaintenanceLease::try_acquire(
            &self.platform_scope,
            maintenance_lease::LeaseName::Storage,
        )
        .await?
        .map(|lease| StorageMaintenanceLock { lease }))
    }

    /// Drain one bounded batch of the wired object store's due purge debts.
    ///
    /// Only debts naming the wired store and due now are selected, oldest
    /// schedule first. Each is deleted with no database transaction open,
    /// then cleared, or its failed attempt is recorded and the debt backs
    /// off, so a failing key never holds back the keys behind it. Debts
    /// owed to any other store are left untouched and counted as foreign.
    /// Call again while the outcome's `due` is non-zero to work through a
    /// backlog.
    ///
    /// # Errors
    ///
    /// Returns storage errors while reading or reconciling pending rows, and a
    /// constraint violation for a non-positive batch size or stuck threshold.
    pub async fn retry_cold_object_purges(
        &self,
        options: ColdPurgeRetryOptions,
    ) -> Result<ColdPurgeRetryOutcome, StorageError> {
        verbs::maintenance::retry_cold_object_purges(
            &self.pool,
            &self.platform_scope,
            self.cold.as_ref(),
            options,
        )
        .await
    }

    /// One object-purge pass: take the storage maintenance lease, then drain
    /// the wired store's due debts in batches of `options`' size until none
    /// is due or `max_batches` ran.
    ///
    /// This is the loop every host would otherwise write, and the one the
    /// Proxiima runtime runs on its own cadence. When another process holds
    /// the lock (another runtime, or `proxiima-mcp maintain-storage`), the
    /// pass drains nothing and reports `skipped`, with current queue counts.
    ///
    /// # Errors
    ///
    /// Returns storage errors from the lock, the drain or the census, and a
    /// constraint violation for invalid options or a dry run.
    pub async fn run_object_purge_pass(
        &self,
        options: ColdPurgeRetryOptions,
        max_batches: u32,
    ) -> Result<ObjectPurgePassOutcome, StorageError> {
        let Some(lock) = self.try_storage_maintenance_lock().await? else {
            return verbs::maintenance::undrained_purge_pass(
                &self.platform_scope,
                self.cold.as_ref(),
                options,
                true,
            )
            .await;
        };
        let pass = self
            .drain_due_object_purge_debt(&lock, options, max_batches)
            .await;
        if let Err(error) = lock.release().await {
            tracing::debug!(%error, "storage maintenance lease release failed; it expires instead");
        }
        pass
    }

    /// [`Self::run_object_purge_pass`] for a caller that already holds the
    /// storage maintenance lease, and so may combine the drain with other
    /// maintenance under one lease. The lease is renewed before each batch.
    ///
    /// # Errors
    ///
    /// As [`Self::run_object_purge_pass`], and [`StorageError::Unavailable`]
    /// when the lease expired before a batch: the pass stops there.
    pub async fn drain_due_object_purge_debt(
        &self,
        held: &StorageMaintenanceLock,
        options: ColdPurgeRetryOptions,
        max_batches: u32,
    ) -> Result<ObjectPurgePassOutcome, StorageError> {
        verbs::maintenance::drain_due_purge_debt(
            &self.pool,
            &self.platform_scope,
            self.cold.as_ref(),
            &held.lease,
            options,
            max_batches,
        )
        .await
    }

    /// The queue the wired store sees, without draining: due, deferred and
    /// stuck debts, and debt owed to other stores.
    ///
    /// # Errors
    ///
    /// Returns storage errors from the census, and a constraint violation
    /// for a non-positive stuck threshold.
    pub async fn object_purge_census(
        &self,
        options: ColdPurgeRetryOptions,
    ) -> Result<ObjectPurgePassOutcome, StorageError> {
        verbs::maintenance::undrained_purge_pass(
            &self.platform_scope,
            self.cold.as_ref(),
            options,
            false,
        )
        .await
    }
}
