use super::*;
use proxiima_core::verbs::goal_write::GoalState;

struct AppNewReplacement;

impl SpiiceBundle for AppNewReplacement {
    fn register(r: &mut SpiiceRegistry) -> Result<(), SpiiceRegistryError> {
        register(r, false)
    }
    fn register_pg_sidecars(r: &mut PgSidecarRegistry) {
        r.add_goal::<GoalV2>();
        let mut schemas = PgMigrationSchemas::new();
        schemas.add_goal_source::<GoalV1>();
        schemas.add_goal::<GoalV2>();
        r.add_evolution(PgSchemaEvolution::new(&EV, schemas, evolve_new));
    }
    fn migrators() -> Vec<NamedMigrator> {
        vec![NamedMigrator::new(SPIICE, migrator())]
    }
}

fn evolve_new(
    input: &proxiima::spiice::MigrationInput,
    plan: &mut proxiima::spiice::MigrationPlan,
) -> Result<(), proxiima_core::StorageError> {
    for source in input.goals() {
        let old = source
            .payload::<GoalV1>()
            .ok_or_else(|| proxiima_core::StorageError::Internal("missing GoalV1".into()))?;
        let payload = GoalPayloadWrite::from_payload(
            source.title(),
            source.text().unwrap_or("goal"),
            GoalV2 {
                key: old.key.clone(),
                label: "v2".into(),
            },
        )
        .map_err(|e| proxiima_core::StorageError::Internal(e.to_string()))?;
        let id = plan.goal(
            source,
            payload,
            MigrationPlacement {
                admission: proxiima::spiice::MigrationAdmission::New,
                series: proxiima::spiice::MigrationSeries::Retain,
            },
            source.pins(),
        )?;
        plan.map_goal(source, id, &[])?;
    }
    Ok(())
}

struct ReplacementFixture {
    db: proxiima_pg_testkit::SplitRoleDb,
    pg: PgMigrationStorage,
    owner: OwnerId,
    authz: AuthzContext,
    topology: GoalTopologyWrite,
    request: IdempotencyKey,
    first: GoalWriteOutcome,
    modified: GoalWriteOutcome,
    abandoned: GoalWriteOutcome,
}

async fn seed_terminal_goal() -> ReplacementFixture {
    let db = split_core_db::clone_split_core_db("proxiima_goal_replacement")
        .await
        .expect("PG required");
    let platform = db.platform_url().to_owned();
    let runtime = db.runtime_url().to_owned();
    let mut ro = SpiiceRegistry::new();
    register(&mut ro, true).unwrap();
    let ro = ro.try_freeze().unwrap();
    let pg = PgMigrationStorage::connect_with_config(
        &platform,
        PgPoolConfig::default(),
        PgTuning::default(),
    )
    .await
    .unwrap();
    let mut so = PgSidecarRegistry::new();
    register_core_pg_sidecars(&mut so);
    so.add_goal::<GoalV1>();
    let fo = so.clone().freeze_against(&ro).unwrap();
    proxiima::run_core_and_spiice_migrations(&pg, AppOld::migrators(), &fo)
        .await
        .unwrap();
    pg.initialize_store_number(0).await.unwrap();
    let owner = OwnerId::new(Uuid::now_v7());
    let user = UserId::new(Uuid::now_v7());
    let authz = authenticated_context(AuthzContext::for_subject_with_role(
        user,
        [(owner, Role::admin())],
        AuthPath::HostBearer,
    ));
    let admin = sqlx::PgPool::connect(&db.admin_url()).await.unwrap();
    insert_owner(&admin, owner).await;
    let old = storage(&runtime, &platform, &ro, so).await;
    let engine = proxiima_core::Engine::new_or_panic_for_tests(ro, Arc::new(old).storage_ports());
    let topology = GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new()).unwrap();
    let request = IdempotencyKey::new("goal-replacement-create").unwrap();
    let (first, modified) =
        create_and_modify_old_goal(&engine, &authz, owner, &topology, &request).await;
    let abandoned = engine
        .transition_goal(
            &authz,
            &proxiima_core::GoalTransitionRequest {
                owner,
                prior_goal_id: modified.goal_id,
                transition: GoalTransitionKind::Abandon,
                authorship: GoalAuthorship::User,
                request_id: IdempotencyKey::new("goal-replacement-abandon").unwrap(),
                author_self_perspective_id: None,
            },
        )
        .await
        .unwrap();

    admin.close().await;
    ReplacementFixture {
        db,
        pg,
        owner,
        authz,
        topology,
        request,
        first,
        modified,
        abandoned,
    }
}

#[tokio::test]
async fn terminal_goal_history_survives_new_admission_identity_replacement() {
    let ReplacementFixture {
        db,
        pg,
        owner,
        authz,
        topology,
        request,
        first,
        modified,
        abandoned,
    } = seed_terminal_goal().await;
    let admin = sqlx::PgPool::connect(&db.admin_url()).await.unwrap();
    let platform = db.platform_url().to_owned();
    let runtime = db.runtime_url().to_owned();
    let mut rn = SpiiceRegistry::new();
    register(&mut rn, false).unwrap();
    let rn = rn.try_freeze().unwrap();
    let mut sn = PgSidecarRegistry::new();
    register_core_pg_sidecars(&mut sn);
    AppNewReplacement::register_pg_sidecars(&mut sn);
    let fn_ = sn.clone().freeze_against(&rn).unwrap();
    proxiima::run_core_and_spiice_migrations(&pg, AppNewReplacement::migrators(), &fn_)
        .await
        .expect("authorized terminal history replacement");
    let terminal = assert_replacement_history(&admin, owner, &first, &modified, &abandoned).await;
    let new = storage(&runtime, &platform, &rn, sn).await;
    let engine2 = proxiima_core::Engine::new_or_panic_for_tests(rn, Arc::new(new).storage_ports());
    let replay = engine2
        .create_goal(
            &authz,
            GoalCreateRequest {
                owner,
                topology,
                title: "goal".into(),
                text: "body".into(),
                payload: GoalV2 {
                    key: "same".into(),
                    label: "v2".into(),
                },
                request_id: request,
                authorship: GoalAuthorship::User,
                author_self_perspective_id: None,
            },
        )
        .await
        .unwrap();
    assert_ne!(replay.goal_id, first.goal_id);
    assert!(replay.idempotent_replay);
    assert_eq!(replay.goal_handle, first.goal_handle);
    assert!(
        engine2
            .transition_goal(
                &authz,
                &proxiima_core::GoalTransitionRequest {
                    owner,
                    prior_goal_id: terminal,
                    transition: GoalTransitionKind::Pause {
                        pending: PendingWork::Keep,
                        reason: proxiima_core::PauseReason::new("blocked").expect("valid reason"),
                    },
                    authorship: GoalAuthorship::User,
                    request_id: IdempotencyKey::new("resurrect-terminal").unwrap(),
                    author_self_perspective_id: None
                }
            )
            .await
            .is_err()
    );
}

async fn assert_replacement_history(
    admin: &sqlx::PgPool,
    owner: OwnerId,
    first: &GoalWriteOutcome,
    modified: &GoalWriteOutcome,
    abandoned: &GoalWriteOutcome,
) -> GoalId {
    let states: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT t,state::text FROM proxiima_core.goal WHERE owner_id=$1 ORDER BY t")
            .bind(owner.into_inner())
            .fetch_all(admin)
            .await
            .unwrap();
    assert_eq!(states.len(), 3);
    assert_eq!(states.iter().filter(|(_, s)| s == "Active").count(), 2);
    assert_eq!(states.iter().filter(|(_, s)| s == "Abandoned").count(), 1);
    assert_eq!(
        states
            .iter()
            .map(|(_, state)| state.as_str())
            .collect::<Vec<_>>(),
        ["Active", "Active", "Abandoned"]
    );
    let handles: Vec<Uuid> =
        sqlx::query_scalar("SELECT DISTINCT handle FROM proxiima_core.goal WHERE owner_id=$1")
            .bind(owner.into_inner())
            .fetch_all(admin)
            .await
            .unwrap();
    assert_eq!(handles, [first.goal_handle.into_inner()]);
    assert!(
        states
            .iter()
            .all(|(id, _)| *id != first.goal_id.into_inner()
                && *id != modified.goal_id.into_inner()
                && *id != abandoned.goal_id.into_inner())
    );
    GoalId::new(states.last().unwrap().0)
}

/// A cutover of every version into a fresh series: one per version when
/// `SPLIT`, else one the versions share.
fn evolve_into_new_series<const SPLIT: bool>(
    input: &proxiima::spiice::MigrationInput,
    plan: &mut proxiima::spiice::MigrationPlan,
) -> Result<(), proxiima_core::StorageError> {
    let shared = plan.new_series();
    for source in input.goals() {
        let old = source
            .payload::<GoalV1>()
            .ok_or_else(|| proxiima_core::StorageError::Internal("missing GoalV1".into()))?;
        let payload = GoalPayloadWrite::from_payload(
            source.title(),
            source.text().unwrap_or("goal"),
            GoalV2 {
                key: old.key.clone(),
                label: "v2".into(),
            },
        )
        .map_err(|e| proxiima_core::StorageError::Internal(e.to_string()))?;
        let series = if SPLIT { plan.new_series() } else { shared };
        let id = plan.goal(
            source,
            payload,
            MigrationPlacement {
                admission: proxiima::spiice::MigrationAdmission::New,
                series: proxiima::spiice::MigrationSeries::Use(series),
            },
            source.pins(),
        )?;
        plan.map_goal(source, id, &[])?;
    }
    Ok(())
}

fn fresh_series(plan: &mut proxiima::spiice::MigrationPlan) -> MigrationPlacement {
    MigrationPlacement {
        admission: proxiima::spiice::MigrationAdmission::New,
        series: proxiima::spiice::MigrationSeries::Use(plan.new_series()),
    }
}

fn v2(
    source: &proxiima::spiice::MigrationGoal,
) -> Result<GoalPayloadWrite, proxiima_core::StorageError> {
    let old = source
        .payload::<GoalV1>()
        .ok_or_else(|| proxiima_core::StorageError::Internal("missing GoalV1".into()))?;
    GoalPayloadWrite::from_payload(
        source.title(),
        source.text().unwrap_or("goal"),
        GoalV2 {
            key: old.key.clone(),
            label: "v2".into(),
        },
    )
    .map_err(|e| proxiima_core::StorageError::Internal(e.to_string()))
}

/// The predecessor moves to a fresh series; the paused result keeps its row
/// and its series.
fn evolve_predecessor_out(
    input: &proxiima::spiice::MigrationInput,
    plan: &mut proxiima::spiice::MigrationPlan,
) -> Result<(), proxiima_core::StorageError> {
    for source in input.goals() {
        let placement = if source.state() == GoalState::Paused {
            MigrationPlacement::RETAIN
        } else {
            fresh_series(plan)
        };
        let id = plan.goal(source, v2(source)?, placement, source.pins())?;
        plan.map_goal(source, id, &[])?;
    }
    Ok(())
}

/// Each version to a fresh series: an active one to `GoalV2`, a paused one
/// to `GoalV3`.
fn evolve_split_by_state(
    input: &proxiima::spiice::MigrationInput,
    plan: &mut proxiima::spiice::MigrationPlan,
) -> Result<(), proxiima_core::StorageError> {
    for source in input.goals() {
        let payload = if source.state() == GoalState::Paused {
            let old = source
                .payload::<GoalV1>()
                .ok_or_else(|| proxiima_core::StorageError::Internal("missing GoalV1".into()))?;
            GoalPayloadWrite::from_payload(
                source.title(),
                source.text().unwrap_or("goal"),
                GoalV3 {
                    key: old.key.clone(),
                },
            )
            .map_err(|e| proxiima_core::StorageError::Internal(e.to_string()))?
        } else {
            v2(source)?
        };
        let placement = fresh_series(plan);
        let id = plan.goal(source, payload, placement, source.pins())?;
        plan.map_goal(source, id, &[])?;
    }
    Ok(())
}

/// Each `GoalV2` version alone to a fresh series as `GoalV4`.
fn evolve_active_again(
    input: &proxiima::spiice::MigrationInput,
    plan: &mut proxiima::spiice::MigrationPlan,
) -> Result<(), proxiima_core::StorageError> {
    for source in input.goals() {
        let old = source
            .payload::<GoalV2>()
            .ok_or_else(|| proxiima_core::StorageError::Internal("missing GoalV2".into()))?;
        let payload = GoalPayloadWrite::from_payload(
            source.title(),
            source.text().unwrap_or("goal"),
            GoalV4 {
                key: old.key.clone(),
            },
        )
        .map_err(|e| proxiima_core::StorageError::Internal(e.to_string()))?;
        let placement = fresh_series(plan);
        let id = plan.goal(source, payload, placement, source.pins())?;
        plan.map_goal(source, id, &[])?;
    }
    Ok(())
}

fn owner_pause(owner: OwnerId, prior: GoalId) -> proxiima_core::GoalTransitionRequest {
    proxiima_core::GoalTransitionRequest {
        owner,
        prior_goal_id: prior,
        transition: GoalTransitionKind::Pause {
            pending: PendingWork::Keep,
            reason: proxiima_core::PauseReason::new("owner pause").expect("valid reason"),
        },
        authorship: GoalAuthorship::User,
        request_id: IdempotencyKey::new("goal-new-series-pause").unwrap(),
        author_self_perspective_id: None,
    }
}

/// A store on the old schema with Goals created and then paused by their
/// owner under one key, each Goal under its own create key.
struct PausedGoals {
    db: proxiima_pg_testkit::SplitRoleDb,
    pg: PgMigrationStorage,
    admin: sqlx::PgPool,
    owner: OwnerId,
    authz: AuthzContext,
    created: Vec<GoalWriteOutcome>,
}

async fn paused_goals(name: &str, goals: usize) -> PausedGoals {
    let db = split_core_db::clone_split_core_db(name)
        .await
        .expect("PG required");
    let platform = db.platform_url().to_owned();
    let mut ro = SpiiceRegistry::new();
    register(&mut ro, true).unwrap();
    let ro = ro.try_freeze().unwrap();
    let pg = PgMigrationStorage::connect_with_config(
        &platform,
        PgPoolConfig::default(),
        PgTuning::default(),
    )
    .await
    .unwrap();
    let mut so = PgSidecarRegistry::new();
    register_core_pg_sidecars(&mut so);
    so.add_goal::<GoalV1>();
    let fo = so.clone().freeze_against(&ro).unwrap();
    proxiima::run_core_and_spiice_migrations(&pg, AppOld::migrators(), &fo)
        .await
        .unwrap();
    pg.initialize_store_number(0).await.unwrap();
    let owner = OwnerId::new(Uuid::now_v7());
    let authz = authenticated_context(AuthzContext::for_subject_with_role(
        UserId::new(Uuid::now_v7()),
        [(owner, Role::admin())],
        AuthPath::HostBearer,
    ));
    let admin = sqlx::PgPool::connect(&db.admin_url()).await.unwrap();
    insert_owner(&admin, owner).await;
    let old = storage(db.runtime_url(), &platform, &ro, so).await;
    let engine = proxiima_core::Engine::new_or_panic_for_tests(ro, Arc::new(old).storage_ports());
    let mut created = Vec::new();
    for goal in 0..goals {
        let outcome = engine
            .create_goal(
                &authz,
                GoalCreateRequest {
                    owner,
                    topology: GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new()).unwrap(),
                    title: "goal".into(),
                    text: "body".into(),
                    payload: GoalV1 { key: "same".into() },
                    request_id: IdempotencyKey::new(format!("goal-new-series-create-{goal}"))
                        .unwrap(),
                    authorship: GoalAuthorship::User,
                    author_self_perspective_id: None,
                },
            )
            .await
            .unwrap();
        engine
            .transition_goal(&authz, &owner_pause(owner, outcome.goal_id))
            .await
            .unwrap();
        created.push(outcome);
    }
    PausedGoals {
        db,
        pg,
        admin,
        owner,
        authz,
        created,
    }
}

/// The registrations of one cutover: the schemas the binary serves, their
/// sidecars and evolutions, and the spiice's migrations.
struct Cutover {
    register: fn(&mut SpiiceRegistry) -> Result<(), SpiiceRegistryError>,
    sidecars: fn(&mut PgSidecarRegistry, proxiima::spiice::SchemaMigrationFn),
    evolve: proxiima::spiice::SchemaMigrationFn,
    migrator: fn() -> Migrator,
}

/// `GoalV1` to `GoalV2` through `evolve`.
fn to_v2(evolve: proxiima::spiice::SchemaMigrationFn) -> Cutover {
    Cutover {
        register: |r| register(r, false),
        sidecars: |r, evolve| {
            r.add_goal::<GoalV2>();
            let mut schemas = PgMigrationSchemas::new();
            schemas.add_goal_source::<GoalV1>();
            schemas.add_goal::<GoalV2>();
            r.add_evolution(PgSchemaEvolution::new(&EV, schemas, evolve));
        },
        evolve,
        migrator,
    }
}

fn register_with(
    r: &mut SpiiceRegistry,
    contract: &'static proxiima_core::spiice::SpiiceContract,
) -> Result<(), SpiiceRegistryError> {
    r.try_add_spiice(SpiiceDescriptor {
        spiice_id: SPIICE.into(),
        display_name: SPIICE.into(),
        package_version: "0".into(),
        author: None,
        provenance: SpiiceProvenance::Builtin,
    })?;
    for schema in contract.schemas {
        match schema.id.name {
            "goal" => r.try_add_goal_schema::<GoalV2>()?,
            "paused" => r.try_add_goal_schema::<GoalV3>()?,
            _ => r.try_add_goal_schema::<GoalV4>()?,
        }
    }
    r.try_add_contract(contract)
}

fn split_sidecars(r: &mut PgSidecarRegistry) {
    let mut schemas = PgMigrationSchemas::new();
    schemas.add_goal_source::<GoalV1>();
    schemas.add_goal::<GoalV2>();
    schemas.add_goal::<GoalV3>();
    r.add_evolution(PgSchemaEvolution::new(
        &EV_SPLIT,
        schemas,
        evolve_split_by_state,
    ));
}

fn split_migrator() -> Migrator {
    with_migration(
        migrator(),
        ANCHOR_SPLIT,
        "CREATE TABLE IF NOT EXISTS evolution_goal_test.goal_v3 (
             t uuid PRIMARY KEY REFERENCES proxiima_core.goal(t) ON DELETE CASCADE,
             key text NOT NULL
         );
         INSERT INTO proxiima_core.spiice_surface(table_name, spiice_id)
             VALUES ('evolution_goal_test.goal_v3','evolution-goal-test')
             ON CONFLICT DO NOTHING;
         SELECT proxiima_core.install_owner_rls(
             'evolution_goal_test', ARRAY[]::text[],
             ARRAY['goal_v1', 'goal_v2', 'goal_v3']::text[], ARRAY[]::text[]);",
    )
}

/// `base` and one more migration of the spiice.
fn with_migration(mut base: Migrator, anchor: i64, sql: &'static str) -> Migrator {
    base.migrations.to_mut().push(Migration::new(
        anchor,
        Cow::Borrowed("goal sidecar"),
        MigrationType::Simple,
        sql.into_sql_str(),
        false,
    ));
    base
}

/// Active versions to `GoalV2` and paused ones to `GoalV3`, each in a fresh
/// series.
fn split_by_state() -> Cutover {
    Cutover {
        register: |r| register_with(r, &SPLIT_CONTRACT),
        sidecars: |r, _| {
            r.add_goal::<GoalV2>();
            r.add_goal::<GoalV3>();
            split_sidecars(r);
        },
        evolve: evolve_split_by_state,
        migrator: split_migrator,
    }
}

/// After `split_by_state`, the `GoalV2` versions alone to a fresh series.
fn active_again() -> Cutover {
    Cutover {
        register: |r| register_with(r, &STEP_CONTRACT),
        sidecars: |r, evolve| {
            r.add_goal::<GoalV3>();
            r.add_goal::<GoalV4>();
            split_sidecars(r);
            let mut schemas = PgMigrationSchemas::new();
            schemas.add_goal_source::<GoalV2>();
            schemas.add_goal::<GoalV4>();
            r.add_evolution(PgSchemaEvolution::new(&EV_STEP, schemas, evolve));
        },
        evolve: evolve_active_again,
        migrator: || {
            with_migration(
                split_migrator(),
                ANCHOR_STEP,
                "CREATE TABLE IF NOT EXISTS evolution_goal_test.goal_v4 (
                     t uuid PRIMARY KEY REFERENCES proxiima_core.goal(t) ON DELETE CASCADE,
                     key text NOT NULL
                 );
                 INSERT INTO proxiima_core.spiice_surface(table_name, spiice_id)
                     VALUES ('evolution_goal_test.goal_v4','evolution-goal-test')
                     ON CONFLICT DO NOTHING;
                 SELECT proxiima_core.install_owner_rls(
                     'evolution_goal_test', ARRAY[]::text[],
                     ARRAY['goal_v1', 'goal_v2', 'goal_v3', 'goal_v4']::text[], ARRAY[]::text[]);",
            )
        },
    }
}

async fn cut_over(
    goals: &PausedGoals,
    cutover: Cutover,
) -> Result<proxiima_core::Engine, proxiima::MigrationError> {
    let mut rn = SpiiceRegistry::new();
    (cutover.register)(&mut rn).unwrap();
    let rn = rn.try_freeze().unwrap();
    let mut sn = PgSidecarRegistry::new();
    register_core_pg_sidecars(&mut sn);
    (cutover.sidecars)(&mut sn, cutover.evolve);
    let fn_ = sn.clone().freeze_against(&rn).unwrap();
    proxiima::run_core_and_spiice_migrations(
        &goals.pg,
        vec![NamedMigrator::new(SPIICE, (cutover.migrator)())],
        &fn_,
    )
    .await?;
    let new = storage(goals.db.runtime_url(), goals.db.platform_url(), &rn, sn).await;
    Ok(proxiima_core::Engine::new_or_panic_for_tests(
        rn,
        Arc::new(new).storage_ports(),
    ))
}

/// The paused version the owner's pause wrote.
async fn paused_version(goals: &PausedGoals) -> Uuid {
    sqlx::query_scalar("SELECT t FROM proxiima_core.goal WHERE owner_id=$1 AND state='Paused'")
        .bind(goals.owner.into_inner())
        .fetch_one(&goals.admin)
        .await
        .unwrap()
}

/// The owner's one active and one paused version, each as (t, series).
async fn active_and_paused(goals: &PausedGoals) -> ((Uuid, Uuid), (Uuid, Uuid)) {
    let versions: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
        "SELECT t, handle, state::text FROM proxiima_core.goal WHERE owner_id=$1 ORDER BY t",
    )
    .bind(goals.owner.into_inner())
    .fetch_all(&goals.admin)
    .await
    .unwrap();
    let in_state = |state: &str| {
        let found: Vec<_> = versions.iter().filter(|v| v.2 == state).collect();
        let [(t, series, _)] = found[..] else {
            panic!("one {state} version: {versions:?}");
        };
        (*t, *series)
    };
    assert_eq!(versions.len(), 2, "{versions:?}");
    (in_state("Active"), in_state("Paused"))
}

/// `Proxiima.Goals.requestReplay`: an edit's key moves with the series of its
/// predecessor, so the exact retry of a pause replays after a cutover that
/// puts the paused Goal and its pause into separate fresh series.
#[tokio::test]
async fn an_edit_replays_after_its_goal_moves_to_a_new_series() {
    let goals = paused_goals("proxiima_goal_new_series", 1).await;
    let engine = cut_over(&goals, to_v2(evolve_into_new_series::<true>))
        .await
        .expect("cutover into new series");
    let versions: Vec<(Uuid, Uuid)> =
        sqlx::query_as("SELECT t, handle FROM proxiima_core.goal WHERE owner_id=$1 ORDER BY t")
            .bind(goals.owner.into_inner())
            .fetch_all(&goals.admin)
            .await
            .unwrap();
    let [
        (migrated_created, created_series),
        (migrated_paused, paused_series),
    ] = versions[..]
    else {
        panic!("two migrated versions: {versions:?}");
    };
    assert_ne!(created_series, paused_series, "a series per version");
    assert_ne!(created_series, goals.created[0].goal_handle.into_inner());

    let retried = engine
        .transition_goal(
            &goals.authz,
            &owner_pause(goals.owner, GoalId::new(migrated_created)),
        )
        .await
        .expect("the exact retry replays");
    assert!(retried.idempotent_replay, "{retried:?}");
    assert_eq!(retried.goal_id, GoalId::new(migrated_paused));
}

/// Two Goals paused under one caller key cannot share one series: their
/// edits would claim one replay identity. The cutover is refused whole and
/// leaves every version and declaration as it was.
#[tokio::test]
async fn a_cutover_that_merges_two_edits_of_one_key_is_refused_whole() {
    let goals = paused_goals("proxiima_goal_merged_edits", 2).await;
    let state = |admin: &sqlx::PgPool| {
        let admin = admin.clone();
        let owner = goals.owner.into_inner();
        async move {
            let versions: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
                "SELECT t, handle, schema_id FROM proxiima_core.goal WHERE owner_id=$1 ORDER BY t",
            )
            .bind(owner)
            .fetch_all(&admin)
            .await
            .unwrap();
            let declarations: Vec<(Uuid, bool, String, serde_json::Value, i32)> = sqlx::query_as(
                "SELECT goal_t, edit_request, request_id, declaration, edge_count
                   FROM proxiima_core.goal_replay_declaration WHERE owner_id=$1 ORDER BY goal_t",
            )
            .bind(owner)
            .fetch_all(&admin)
            .await
            .unwrap();
            (versions, declarations)
        }
    };
    let before = state(&goals.admin).await;
    assert_eq!(before.0.len(), 4, "two created and two paused versions");
    let refused = cut_over(&goals, to_v2(evolve_into_new_series::<false>))
        .await
        .expect_err("two edits of one key in one series");
    assert!(
        matches!(
            refused,
            proxiima::MigrationError::SchemaEvolution(
                proxiima_core::StorageError::ConstraintViolation(_)
            )
        ),
        "{refused:?}"
    );
    assert_eq!(state(&goals.admin).await, before, "nothing moved");
}

/// `Proxiima.Goals.requestReplay`: an edit's key follows its predecessor even
/// when a later step moves the predecessor alone, so the exact retry of a
/// pause still replays instead of pausing again.
#[tokio::test]
async fn an_edit_replays_after_a_later_step_moves_its_predecessor_alone() {
    let goals = paused_goals("proxiima_goal_predecessor_alone", 1).await;
    let paused = paused_version(&goals).await;
    drop(
        cut_over(&goals, split_by_state())
            .await
            .expect("split by state"),
    );
    let engine = cut_over(&goals, active_again())
        .await
        .expect("the active version moves alone");
    let ((migrated_active, active_series), (migrated_paused, paused_series)) =
        active_and_paused(&goals).await;
    assert_ne!(active_series, paused_series);
    assert_ne!(migrated_paused, paused, "the pause moved in step one");

    let retried = engine
        .transition_goal(
            &goals.authz,
            &owner_pause(goals.owner, GoalId::new(migrated_active)),
        )
        .await
        .expect("the exact retry replays");
    assert!(retried.idempotent_replay, "{retried:?}");
    assert_eq!(retried.goal_id, GoalId::new(migrated_paused));
}

/// `Proxiima.Goals.requestReplay`: a paused result that keeps its row while
/// its predecessor moves holds no copy of the edit's key, so the exact retry
/// replays and a fresh edit of that Goal under the same caller key is new.
#[tokio::test]
async fn a_retained_result_holds_no_key_of_the_edit_that_wrote_it() {
    let goals = paused_goals("proxiima_goal_retained_result", 1).await;
    let engine = cut_over(&goals, to_v2(evolve_predecessor_out))
        .await
        .expect("the predecessor moves out");
    let ((migrated_active, active_series), (retained, paused_series)) =
        active_and_paused(&goals).await;
    assert_eq!(
        paused_series,
        goals.created[0].goal_handle.into_inner(),
        "the pause keeps its series"
    );
    assert_ne!(active_series, paused_series);

    let retried = engine
        .transition_goal(
            &goals.authz,
            &owner_pause(goals.owner, GoalId::new(migrated_active)),
        )
        .await
        .expect("the exact retry replays");
    assert!(retried.idempotent_replay, "{retried:?}");
    assert_eq!(retried.goal_id, GoalId::new(retained));

    let resumed = engine
        .transition_goal(
            &goals.authz,
            &proxiima_core::GoalTransitionRequest {
                transition: GoalTransitionKind::Resume,
                ..owner_pause(goals.owner, GoalId::new(retained))
            },
        )
        .await
        .expect("a fresh edit of the retained Goal under the same caller key");
    assert!(!resumed.idempotent_replay, "{resumed:?}");
}

/// A restore of an earlier release's data: the owner's edit declarations
/// stored with a version no verb has anymore, written with the declaration
/// guard off.
async fn stored_by_an_earlier_release(goals: &PausedGoals) {
    let mut tx = goals.admin.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role = replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    let restored = sqlx::query(
        "UPDATE proxiima_core.goal_replay_declaration
            SET declaration = jsonb_set(declaration, '{version}', '0')
          WHERE owner_id = $1 AND edit_request",
    )
    .bind(goals.owner.into_inner())
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(restored.rows_affected(), 1, "the pause");
}

/// The exact retry of the owner's pause of `prior` finds its declaration and
/// is refused as stored by an earlier release: it neither pauses again nor
/// misses the key.
async fn assert_retry_refused_as_an_earlier_releases(
    goals: &PausedGoals,
    engine: &proxiima_core::Engine,
    prior: Uuid,
) {
    let versions = |admin: &sqlx::PgPool| {
        let admin = admin.clone();
        async move {
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM proxiima_core.goal")
                .fetch_one(&admin)
                .await
                .unwrap()
        }
    };
    let before = versions(&goals.admin).await;
    let refused = engine
        .transition_goal(&goals.authz, &owner_pause(goals.owner, GoalId::new(prior)))
        .await
        .expect_err("an earlier release's declaration answers only a refusal");
    assert!(refused.to_string().contains("earlier release"), "{refused}");
    assert_eq!(versions(&goals.admin).await, before, "no second pause");
}

/// `Proxiima.Goals.requestReplay`: an edit an earlier release declared moves
/// with its predecessor, whose columns say where it hangs, so its key is found
/// after a cutover that moves the predecessor and its pause apart.
#[tokio::test]
async fn an_earlier_releases_edit_is_found_after_its_goal_moves_to_a_new_series() {
    let goals = paused_goals("proxiima_goal_earlier_release_new_series", 1).await;
    stored_by_an_earlier_release(&goals).await;
    let engine = cut_over(&goals, to_v2(evolve_into_new_series::<true>))
        .await
        .expect("cutover into new series");
    let migrated_created: Uuid =
        sqlx::query_scalar("SELECT t FROM proxiima_core.goal WHERE owner_id=$1 AND state='Active'")
            .bind(goals.owner.into_inner())
            .fetch_one(&goals.admin)
            .await
            .unwrap();
    assert_retry_refused_as_an_earlier_releases(&goals, &engine, migrated_created).await;
}

/// The same when a later step moves the predecessor alone, which the old body
/// of an earlier release's declaration could not follow.
#[tokio::test]
async fn an_earlier_releases_edit_is_found_after_a_later_step_moves_its_predecessor_alone() {
    let goals = paused_goals("proxiima_goal_earlier_release_predecessor_alone", 1).await;
    stored_by_an_earlier_release(&goals).await;
    drop(
        cut_over(&goals, split_by_state())
            .await
            .expect("split by state"),
    );
    let engine = cut_over(&goals, active_again())
        .await
        .expect("the active version moves alone");
    let ((migrated_active, _), _) = active_and_paused(&goals).await;
    assert_retry_refused_as_an_earlier_releases(&goals, &engine, migrated_active).await;
}
