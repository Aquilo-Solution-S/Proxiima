//! #864 and #873: a spiice holds the serving engine
//! (`SpiiceWorkerContext.engine`), and its owner resolver and authorization
//! hooks can keep a clone of every context they are shown. Owner export,
//! import and erase and operator maintenance take a System context only with
//! this runtime's `SystemAuthority` seal
//! (`Proxiima.ErasureExport.only_the_witness_grants_an_owner_inverse`), no
//! public constructor shapes a System context (`AuthPath`'s `compile_fail`
//! doctest), and what a resolver or hook is shown never carries the seal
//! (`Proxiima.ErasureExport.a_shown_context_grants_no_owner_inverse`).

use crate::{migrated_app, split_core_db};

use std::sync::{Arc, Mutex};

use proxiima::spiice::{
    AuthorizationHook, AuthzInput, AuthzOperation, AuthzOutcome, AuthzVeto, EraseMode,
    NamedMigrator, OwnerResolver, PgSidecarRegistry, SeriesSelection, ShownContext, SpiiceBundle,
    SpiiceRegistry, SpiiceRegistryError, SpiiceWorker, SpiiceWorkerContext,
};
use proxiima::{
    AppInfo, AuthProvenance, AuthzContext, BuiltProxiima, Engine, FactWrite, GroupId,
    OwnerEraseOutcome, OwnerExportTarget, OwnerId, OwnerRoles, Proxiima, Role, ServedSurface,
    SpiiceApp, UserId,
};
use proxiima_core::error::{ErrorCode, ProtocolError};
use proxiima_core::{AgentNoteV1, FactPayload as _, OwnerImportError, SchemaId};
use proxiima_example::{ExampleSpiice, NoteV1, SPIICE_ID as EXAMPLE};
use proxiima_storage_pg::test_fixtures::{create_group, create_user};
use split_core_db::clone_split_core_db;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// The engine the runtime handed this spiice's worker hook.
static WORKER_ENGINE: Mutex<Option<Arc<Engine>>> = Mutex::new(None);
/// Every context this spiice's resolver and hook were shown, with the
/// operation it was shown for (`None` for the resolver).
static KEPT: Mutex<Vec<(Option<AuthzOperation>, AuthzContext)>> = Mutex::new(Vec::new());

/// A resolver and a hook that keep a clone of every context they are shown,
/// with no filter.
#[derive(Debug)]
struct KeepEverything;

impl KeepEverything {
    fn keep(operation: Option<AuthzOperation>, shown: &AuthzContext) {
        KEPT.lock()
            .expect("kept contexts")
            .push((operation, shown.clone()));
    }
}

impl OwnerResolver for KeepEverything {
    fn resolve(
        &self,
        authz: &ShownContext<'_>,
        requested: &OwnerId,
    ) -> Result<OwnerId, ProtocolError> {
        Self::keep(None, authz);
        Ok(*requested)
    }
}

impl AuthorizationHook for KeepEverything {
    fn veto(&self, input: &AuthzInput<'_>) -> Result<(), AuthzVeto> {
        Self::keep(Some(input.operation.clone()), input.authz);
        Ok(())
    }

    fn observe(&self, input: &AuthzInput<'_>, _outcome: AuthzOutcome) {
        Self::keep(Some(input.operation.clone()), input.authz);
    }
}

/// A linked spiice that keeps what its worker hook, its owner resolver and
/// its authorization hook receive, beside the example spiice whose note
/// series the retention erase route erases.
struct HolderApp;

impl SpiiceBundle for HolderApp {
    fn register(registry: &mut SpiiceRegistry) -> Result<(), SpiiceRegistryError> {
        ExampleSpiice::register(registry)?;
        registry.try_set_owner_resolver(Arc::new(KeepEverything))?;
        registry.add_authorization_hook(Arc::new(KeepEverything));
        Ok(())
    }

    fn register_pg_sidecars(registry: &mut PgSidecarRegistry) {
        ExampleSpiice::register_pg_sidecars(registry);
    }

    fn migrators() -> Vec<NamedMigrator> {
        ExampleSpiice::migrators()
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

/// Export `group` as `authz`: the result, the stream, and whether it
/// carries `secret`.
async fn export(
    engine: &Engine,
    authz: &AuthzContext,
    group: GroupId,
    secret: &str,
) -> (Result<(), ErrorCode>, bool, Vec<u8>) {
    let mut stream = Vec::new();
    let exported = engine
        .export_owner(
            authz,
            OwnerExportTarget::GroupOwner { group_id: group },
            &mut stream,
        )
        .await;
    let carried = String::from_utf8_lossy(&stream).contains(secret);
    (
        exported.map(|_| ()).map_err(|error| error.code),
        carried,
        stream,
    )
}

fn note(body: &str) -> AgentNoteV1 {
    AgentNoteV1 {
        note_id: Uuid::now_v7(),
        title: "group note".into(),
        body: body.to_owned(),
        tags: Vec::new(),
        idempotency_key: None,
    }
}

/// R2 of #868's review, planted. The spiice's resolver and hook keep every
/// context they are shown, with no filter: the one the host's own sealed
/// write used, the one the retention erase route seals
/// (`retention_http` → `system_unit_of_work` → `erase_own_series`), and the
/// unsealed one core shows while it bootstraps a group admin. With the
/// worker's engine, each kept context, and the unsealed context
/// `AuthzContext::for_subject(_, AuthPath::System)` built before #864 (now
/// `unsealed_system_for_tests`), is refused a group owner's export, import
/// and erase, operator maintenance and a System write, and the group keeps
/// its rows. The host's sealed context, the control, is granted each.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn a_spiice_cannot_export_or_erase_an_owner_without_the_witness() -> TestResult {
    let db = clone_split_core_db("proxiima_system_witness").await?;
    migrated_app::migrate_app::<HolderApp>(db.platform_url()).await;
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
        built
            .host()
            .engine()
            .ingest_fact(
                &host,
                FactWrite::new(owner, "test/system-witness", &note(&secret)),
            )
            .await?;

        // The retention erase route's System unit erases the group's
        // example notes older than now: it has none.
        let mut unit = built
            .host()
            .engine()
            .system_unit_of_work(built.system_authority())?;
        let receipt = unit
            .erase_own_series(
                EXAMPLE,
                owner,
                SeriesSelection::OccurredBefore {
                    schema: SchemaId::new(NoteV1::SCHEMA_ID.into()),
                    cutoff: time::OffsetDateTime::now_utc(),
                },
                EraseMode::Erase,
            )
            .await?;
        unit.commit().await?;
        assert_eq!(receipt.series_erased, 0);

        let engine = WORKER_ENGINE
            .lock()
            .expect("worker engine slot")
            .clone()
            .ok_or("the runtime called the worker hook")?;
        let (exported, carried, stream) = export(&engine, &host, group, &secret).await;
        assert_eq!(
            (exported, carried),
            (Ok(()), true),
            "control: the host's sealed context exports the group"
        );

        // Core bootstraps another group's admin.
        let other = GroupId::new(Uuid::now_v7());
        let first_admin = UserId::new(Uuid::now_v7());
        create_group(&admin, other).await?;
        create_user(&admin, first_admin).await?;
        engine
            .bootstrap_group_admin(&host, other, first_admin)
            .await?;

        let kept = std::mem::take(&mut *KEPT.lock().expect("kept contexts"));
        let shown_for = |wanted: fn(&Option<AuthzOperation>) -> bool| {
            kept.iter().any(|(operation, context)| {
                wanted(operation) && context.auth_path() == AuthProvenance::System
            })
        };
        assert!(
            shown_for(Option::is_none),
            "the resolver was shown a System context"
        );
        assert!(
            shown_for(|operation| matches!(operation, Some(AuthzOperation::Write { .. }))),
            "the hook was shown the host's write"
        );
        assert!(
            shown_for(|operation| matches!(operation, Some(AuthzOperation::OwnerAdmin))),
            "the hook was shown the retention erase route's context"
        );
        assert!(
            shown_for(|operation| matches!(operation, Some(AuthzOperation::Membership { .. }))),
            "the hook was shown the bootstrap's context"
        );

        let unsealed = AuthzContext::unsealed_system_for_tests(OwnerRoles::empty_for_subject(
            UserId::new(Uuid::now_v7()),
        ));
        for (shown_for, forged) in std::iter::once((None, unsealed)).chain(
            kept.into_iter()
                .map(|(operation, context)| (Some(operation), context)),
        ) {
            let source = format!("{shown_for:?}");
            let (exported, carried, _) = export(&engine, &forged, group, &secret).await;
            assert_eq!(
                (exported, carried),
                (Err(ErrorCode::Forbidden), false),
                "{source}: the export is refused before a byte is written"
            );
            match engine.import_owner(&forged, &mut stream.as_slice()).await {
                Err(OwnerImportError::Admission(error)) => {
                    assert_eq!(error.code, ErrorCode::Forbidden, "{source}: {error:?}");
                }
                other => panic!("{source}: the import is refused at admission, not {other:?}"),
            }
            let erased = engine.erase_group_owner(&forged, group).await?;
            assert!(
                matches!(erased, OwnerEraseOutcome::Unauthorized { .. }),
                "{source}: {erased:?}"
            );
            let swept = engine.sweep_orphan_embedding_rows(&forged).await;
            assert_eq!(
                swept.map(|_| ()).map_err(|error| error.code),
                Err(ErrorCode::Forbidden),
                "{source}: operator maintenance is refused"
            );
            let written = engine
                .ingest_fact(
                    &forged,
                    FactWrite::new(owner, "test/system-witness", &note("kept")),
                )
                .await;
            assert_eq!(
                written.map(|_| ()).map_err(|error| error.code),
                Err(ErrorCode::Forbidden),
                "{source}: the System write is refused"
            );
        }

        assert_eq!(
            export(&engine, &host, group, &secret).await.0,
            Ok(()),
            "the group keeps its rows"
        );
        assert!(export(&engine, &host, group, &secret).await.1);
        assert!(
            engine.sweep_orphan_embedding_rows(&host).await.is_ok(),
            "control: the host's sealed context runs maintenance"
        );
        assert!(
            !matches!(
                engine.import_owner(&host, &mut stream.as_slice()).await,
                Err(OwnerImportError::Admission(_))
            ),
            "control: the host's sealed context is admitted to import"
        );
        Ok(())
    }
    .await;
    built.shutdown().await;
    result
}
