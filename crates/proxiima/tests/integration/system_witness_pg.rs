//! #864: a spiice holds the serving engine (`SpiiceWorkerContext.engine`) and
//! sees every context its authorization hooks observe. Owner export and erase
//! take a System context only with this runtime's `SystemAuthority` seal
//! (`Proxiima.ErasureExport.only_the_witness_grants_an_owner_inverse`), and no
//! public constructor shapes a System context: `AuthPath` has no System path
//! (its `compile_fail` doctest).

use crate::split_core_db;

use std::sync::{Arc, Mutex};

use proxiima::spiice::{
    AuthorizationHook, AuthzInput, AuthzOperation, AuthzOutcome, NamedMigrator, SpiiceBundle,
    SpiiceRegistry, SpiiceRegistryError, SpiiceWorker, SpiiceWorkerContext,
};
use proxiima::{
    AppInfo, AuthProvenance, AuthzContext, BuiltProxiima, Engine, FactWrite, GroupId,
    OwnerEraseOutcome, OwnerExportTarget, OwnerId, OwnerRoles, Proxiima, Role, ServedSurface,
    SpiiceApp, UserId,
};
use proxiima_core::AgentNoteV1;
use proxiima_core::error::ErrorCode;
use proxiima_storage_pg::test_fixtures::{create_group, create_user};
use split_core_db::clone_split_core_db;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// The engine the runtime handed this spiice's worker hook.
static WORKER_ENGINE: Mutex<Option<Arc<Engine>>> = Mutex::new(None);
/// The System contexts this spiice's hook saw on a membership change.
static OBSERVED_SYSTEM: Mutex<Vec<AuthzContext>> = Mutex::new(Vec::new());

/// Keeps a clone of every System context a membership change shows it.
#[derive(Debug)]
struct KeepSystemContexts;

impl AuthorizationHook for KeepSystemContexts {
    fn observe(&self, input: &AuthzInput<'_>, _outcome: AuthzOutcome) {
        if matches!(input.operation, AuthzOperation::Membership { .. })
            && input.authz.auth_path() == AuthProvenance::System
        {
            OBSERVED_SYSTEM
                .lock()
                .expect("observed contexts")
                .push(input.authz.clone());
        }
    }
}

/// A linked spiice that keeps what its worker hook and its authorization
/// hook receive.
struct HolderApp;

impl SpiiceBundle for HolderApp {
    fn register(registry: &mut SpiiceRegistry) -> Result<(), SpiiceRegistryError> {
        registry.add_authorization_hook(Arc::new(KeepSystemContexts));
        Ok(())
    }

    fn migrators() -> Vec<NamedMigrator> {
        Vec::new()
    }

    fn spawn_workers(ctx: &SpiiceWorkerContext) -> Vec<SpiiceWorker> {
        *WORKER_ENGINE.lock().expect("worker engine slot") = Some(ctx.engine.clone());
        Vec::new()
    }
}

impl SpiiceApp for HolderApp {
    fn app_info() -> AppInfo {
        AppInfo {
            id: "system-witness-holder",
            title: "System Witness Holder",
            version: "1",
        }
    }
}

/// Export `group` as `authz`: the result and whether the stream carries
/// `secret`.
async fn export(
    engine: &Engine,
    authz: &AuthzContext,
    group: GroupId,
    secret: &str,
) -> (Result<(), ErrorCode>, bool) {
    let mut stream = Vec::new();
    let exported = engine
        .export_owner(
            authz,
            OwnerExportTarget::GroupOwner { group_id: group },
            &mut stream,
        )
        .await;
    let carried = String::from_utf8_lossy(&stream).contains(secret);
    (exported.map(|_| ()).map_err(|error| error.code), carried)
}

/// Step 1 of #864 planted after the fix. The worker's engine is asked for a
/// group owner's export and erase with each System context a spiice can get
/// without the witness: the unsealed context `AuthzContext::for_subject(_,
/// AuthPath::System)` built before #864 (now `unsealed_system_for_tests`),
/// and the one core shows its hooks while it bootstraps a group admin. Each
/// is refused, and the group keeps its rows. The host's sealed context, the
/// control, exports the same group.
#[tokio::test]
async fn a_spiice_cannot_export_or_erase_an_owner_without_the_witness() -> TestResult {
    let db = clone_split_core_db("proxiima_system_witness").await?;
    let admin = sqlx::PgPool::connect(&db.admin_url()).await?;
    let group = GroupId::new(Uuid::now_v7());
    let owner = OwnerId::from(group);
    create_group(&admin, group).await?;
    let built: BuiltProxiima = Proxiima::<HolderApp>::app()
        .configure(|b| {
            b.database_url(db.runtime_url())
                .store_number(0)
                .platform_database_url(db.platform_url())
                .owner(OwnerId::from(UserId::new(Uuid::now_v7())))
                .served_surface(ServedSurface::All)
        })
        .build()
        .await?;
    let result: TestResult = async {
        // The host writes one Fact for the group with its witness.
        let roles = OwnerRoles::for_subject(UserId::new(Uuid::now_v7()), [(owner, Role::admin())])?;
        let host = AuthzContext::for_system(built.system_authority(), roles);
        let secret = format!("held by the group only {}", Uuid::now_v7());
        let note = AgentNoteV1 {
            note_id: Uuid::now_v7(),
            title: "group note".into(),
            body: secret.clone(),
            tags: Vec::new(),
            idempotency_key: None,
        };
        built
            .host()
            .engine()
            .ingest_fact(&host, FactWrite::new(owner, "test/system-witness", &note))
            .await?;

        let engine = WORKER_ENGINE
            .lock()
            .expect("worker engine slot")
            .clone()
            .ok_or("the runtime called the worker hook")?;
        assert_eq!(
            export(&engine, &host, group, &secret).await,
            (Ok(()), true),
            "control: the host's sealed context exports the group"
        );

        // Core bootstraps another group's admin; the spiice's hook keeps the
        // System context it is shown.
        let other = GroupId::new(Uuid::now_v7());
        let first_admin = UserId::new(Uuid::now_v7());
        create_group(&admin, other).await?;
        create_user(&admin, first_admin).await?;
        engine
            .bootstrap_group_admin(&host, other, first_admin)
            .await?;
        let observed = std::mem::take(&mut *OBSERVED_SYSTEM.lock().expect("observed contexts"));
        assert!(
            !observed.is_empty(),
            "the hook saw the bootstrap's System context"
        );

        let unsealed = AuthzContext::unsealed_system_for_tests(OwnerRoles::empty_for_subject(
            UserId::new(Uuid::now_v7()),
        ));
        for (source, forged) in std::iter::once(("unsealed", unsealed))
            .chain(observed.into_iter().map(|context| ("hook", context)))
        {
            assert_eq!(
                export(&engine, &forged, group, &secret).await,
                (Err(ErrorCode::Forbidden), false),
                "{source}: the export is refused before a byte is written"
            );
            let erased = engine.erase_group_owner(&forged, group).await?;
            assert!(
                matches!(erased, OwnerEraseOutcome::Unauthorized { .. }),
                "{source}: {erased:?}"
            );
        }

        assert_eq!(
            export(&engine, &host, group, &secret).await,
            (Ok(()), true),
            "the group keeps its rows"
        );
        Ok(())
    }
    .await;
    built.shutdown().await;
    result
}
