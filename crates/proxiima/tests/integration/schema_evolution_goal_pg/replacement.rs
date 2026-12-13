use super::*;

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

type Payload =
    fn(&proxiima::spiice::MigrationGoal) -> Result<GoalPayloadWrite, proxiima_core::StorageError>;

fn new_admission_in(series: Uuid) -> MigrationPlacement {
    MigrationPlacement {
        admission: proxiima::spiice::MigrationAdmission::New,
        series: proxiima::spiice::MigrationSeries::Use(series),
    }
}

/// Every version, each as `payload`, into one fresh series, in order.
fn move_whole(
    input: &proxiima::spiice::MigrationInput,
    plan: &mut proxiima::spiice::MigrationPlan,
    payload: Payload,
) -> Result<(), proxiima_core::StorageError> {
    let series = plan.new_series();
    for source in input.goals() {
        let id = plan.goal(
            source,
            payload(source)?,
            new_admission_in(series),
            source.pins(),
        )?;
        plan.map_goal(source, id, &[])?;
    }
    Ok(())
}

/// `GoalV1` to `GoalV2`, moved whole into a fresh series.
fn evolve_whole(
    input: &proxiima::spiice::MigrationInput,
    plan: &mut proxiima::spiice::MigrationPlan,
) -> Result<(), proxiima_core::StorageError> {
    move_whole(input, plan, v2)
}

/// `GoalV2` to `GoalV4`, moved whole into a fresh series.
fn evolve_whole_again(
    input: &proxiima::spiice::MigrationInput,
    plan: &mut proxiima::spiice::MigrationPlan,
) -> Result<(), proxiima_core::StorageError> {
    move_whole(input, plan, v4)
}

/// `MigrationPlacement::NEW` for each version: a fresh series per version.
fn evolve_parted(
    input: &proxiima::spiice::MigrationInput,
    plan: &mut proxiima::spiice::MigrationPlan,
) -> Result<(), proxiima_core::StorageError> {
    for source in input.goals() {
        let id = plan.goal(source, v2(source)?, MigrationPlacement::NEW, source.pins())?;
        plan.map_goal(source, id, &[])?;
    }
    Ok(())
}

/// The series copied whole into two successor series.
fn evolve_split_whole(
    input: &proxiima::spiice::MigrationInput,
    plan: &mut proxiima::spiice::MigrationPlan,
) -> Result<(), proxiima_core::StorageError> {
    let (left, right) = (plan.new_series(), plan.new_series());
    for source in input.goals() {
        let primary = plan.goal(source, v2(source)?, new_admission_in(left), source.pins())?;
        let key = source
            .payload::<GoalV1>()
            .expect("a GoalV1 source")
            .key
            .clone();
        let copy = GoalPayloadWrite::from_payload(
            source.title(),
            source.text().unwrap_or("goal"),
            GoalV2 {
                key: format!("{key}-copy"),
                label: "v2".into(),
            },
        )
        .map_err(|e| proxiima_core::StorageError::Internal(e.to_string()))?;
        let copy = plan.goal(source, copy, new_admission_in(right), source.pins())?;
        plan.map_goal(source, primary, &[copy])?;
    }
    Ok(())
}

/// Every source series merged version by version into one fresh series: the
/// `k`-th version of each series into one target.
fn evolve_merged_by_version(
    input: &proxiima::spiice::MigrationInput,
    plan: &mut proxiima::spiice::MigrationPlan,
) -> Result<(), proxiima_core::StorageError> {
    let mut series = Vec::<Vec<&proxiima::spiice::MigrationGoal>>::new();
    for source in input.goals() {
        match series
            .iter_mut()
            .find(|versions| versions[0].series() == source.series())
        {
            Some(versions) => versions.push(source),
            None => series.push(vec![source]),
        }
    }
    let target_series = plan.new_series();
    for (k, first) in series[0].iter().enumerate() {
        let id = plan.goal(
            first,
            v2(first)?,
            new_admission_in(target_series),
            first.pins(),
        )?;
        for versions in &series {
            plan.map_goal(versions[k], id, &[])?;
        }
    }
    Ok(())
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

fn v4(
    source: &proxiima::spiice::MigrationGoal,
) -> Result<GoalPayloadWrite, proxiima_core::StorageError> {
    let old = source
        .payload::<GoalV2>()
        .ok_or_else(|| proxiima_core::StorageError::Internal("missing GoalV2".into()))?;
    GoalPayloadWrite::from_payload(
        source.title(),
        source.text().unwrap_or("goal"),
        GoalV4 {
            key: old.key.clone(),
        },
    )
    .map_err(|e| proxiima_core::StorageError::Internal(e.to_string()))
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

/// A store on the old schema with one Fact, `basis`, and the Goal versions
/// a test writes.
struct OldStore {
    db: proxiima_pg_testkit::SplitRoleDb,
    pg: PgMigrationStorage,
    admin: sqlx::PgPool,
    owner: OwnerId,
    authz: AuthzContext,
    basis: proxiima_core::MemoryId,
    created: Vec<GoalWriteOutcome>,
}

async fn old_store(name: &str) -> (OldStore, proxiima_core::Engine) {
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
    let basis = proxiima_storage_pg::test_fixtures::TestNote::new("basis", "the goal's basis")
        .create(&old, owner)
        .await
        .unwrap()
        .memory_id;
    let engine = proxiima_core::Engine::new_or_panic_for_tests(ro, Arc::new(old).storage_ports());
    let store = OldStore {
        db,
        pg,
        admin,
        owner,
        authz,
        basis,
        created: Vec::new(),
    };
    (store, engine)
}

async fn create(
    engine: &proxiima_core::Engine,
    store: &OldStore,
    key: &str,
    evidence: Vec<GoalEvidenceRef>,
) -> GoalWriteOutcome {
    engine
        .create_goal(
            &store.authz,
            GoalCreateRequest {
                owner: store.owner,
                topology: GoalTopologyWrite::new(Vec::new(), Vec::new(), evidence).unwrap(),
                title: "goal".into(),
                text: "body".into(),
                payload: GoalV1 { key: key.into() },
                request_id: IdempotencyKey::new(format!("goal-new-series-create-{key}")).unwrap(),
                authorship: GoalAuthorship::User,
                author_self_perspective_id: None,
            },
        )
        .await
        .unwrap()
}

/// Goals created and then paused by their owner under one key, each Goal
/// under its own create key.
async fn paused_goals(name: &str, goals: usize) -> OldStore {
    let (mut store, engine) = old_store(name).await;
    for goal in 0..goals {
        let outcome = create(&engine, &store, &goal.to_string(), Vec::new()).await;
        engine
            .transition_goal(&store.authz, &owner_pause(store.owner, outcome.goal_id))
            .await
            .unwrap();
        store.created.push(outcome);
    }
    store
}

/// The issue's Goal: a set that declares `basis` as evidence, then a start.
/// With `paused_other`, a second Goal created after the start and paused.
async fn started_goal(name: &str, paused_other: bool) -> OldStore {
    let (mut store, engine) = old_store(name).await;
    let set = create(
        &engine,
        &store,
        "started",
        vec![GoalEvidenceRef::new(store.basis)],
    )
    .await;
    engine
        .transition_goal(
            &store.authz,
            &proxiima_core::GoalTransitionRequest {
                transition: GoalTransitionKind::Start,
                request_id: IdempotencyKey::new("goal-new-series-start").unwrap(),
                ..owner_pause(store.owner, set.goal_id)
            },
        )
        .await
        .unwrap();
    store.created.push(set);
    if paused_other {
        let other = create(&engine, &store, "other", Vec::new()).await;
        engine
            .transition_goal(&store.authz, &owner_pause(store.owner, other.goal_id))
            .await
            .unwrap();
        store.created.push(other);
    }
    store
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

/// After `to_v2(evolve_whole)`, `GoalV2` to `GoalV4`, moved whole again.
fn to_v4() -> Cutover {
    Cutover {
        register: |r| {
            r.try_add_spiice(SpiiceDescriptor {
                spiice_id: SPIICE.into(),
                display_name: SPIICE.into(),
                package_version: "0".into(),
                author: None,
                provenance: SpiiceProvenance::Builtin,
            })?;
            r.try_add_goal_schema::<GoalV4>()?;
            r.try_add_contract(&STEP_CONTRACT)
        },
        sidecars: |r, evolve| {
            r.add_goal::<GoalV4>();
            let mut schemas = PgMigrationSchemas::new();
            schemas.add_goal_source::<GoalV1>();
            schemas.add_goal::<GoalV2>();
            r.add_evolution(PgSchemaEvolution::new(&EV, schemas, evolve_whole));
            let mut schemas = PgMigrationSchemas::new();
            schemas.add_goal_source::<GoalV2>();
            schemas.add_goal::<GoalV4>();
            r.add_evolution(PgSchemaEvolution::new(&EV_STEP, schemas, evolve));
        },
        evolve: evolve_whole_again,
        migrator: || {
            let mut base = migrator();
            base.migrations.to_mut().push(Migration::new(
                ANCHOR_STEP,
                Cow::Borrowed("goal sidecar"),
                MigrationType::Simple,
                "CREATE TABLE IF NOT EXISTS evolution_goal_test.goal_v4 (
                     t uuid PRIMARY KEY REFERENCES proxiima_core.goal(t) ON DELETE CASCADE,
                     key text NOT NULL
                 );
                 INSERT INTO proxiima_core.spiice_surface(table_name, spiice_id)
                     VALUES ('evolution_goal_test.goal_v4','evolution-goal-test')
                     ON CONFLICT DO NOTHING;
                 SELECT proxiima_core.install_owner_rls(
                     'evolution_goal_test', ARRAY[]::text[],
                     ARRAY['goal_v1', 'goal_v2', 'goal_v4']::text[], ARRAY[]::text[]);"
                    .into_sql_str(),
                false,
            ));
            base
        },
    }
}

async fn cut_over(
    goals: &OldStore,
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

/// The owner's Goal versions as (t, series, state), in `t` order.
async fn versions(goals: &OldStore) -> Vec<(Uuid, Uuid, String)> {
    sqlx::query_as(
        "SELECT t, handle, state::text FROM proxiima_core.goal WHERE owner_id=$1 ORDER BY t",
    )
    .bind(goals.owner.into_inner())
    .fetch_all(&goals.admin)
    .await
    .unwrap()
}

/// The owner's Goal heads as (series, state), in `t` order.
async fn heads(goals: &OldStore) -> Vec<(Uuid, String)> {
    sqlx::query_as(
        "SELECT h.handle, g.state::text FROM proxiima_core.goal_head h
           JOIN proxiima_core.goal g ON g.t = h.t
          WHERE h.owner_id=$1 ORDER BY h.t",
    )
    .bind(goals.owner.into_inner())
    .fetch_all(&goals.admin)
    .await
    .unwrap()
}

/// Every Goal row, head and replay declaration of the owner.
async fn stored(goals: &OldStore) -> impl PartialEq + std::fmt::Debug {
    let declarations: Vec<(Uuid, bool, String, serde_json::Value, i32)> = sqlx::query_as(
        "SELECT goal_t, edit_request, request_id, declaration, edge_count
           FROM proxiima_core.goal_replay_declaration WHERE owner_id=$1 ORDER BY goal_t",
    )
    .bind(goals.owner.into_inner())
    .fetch_all(&goals.admin)
    .await
    .unwrap();
    (
        goal_evidence_rows(&goals.admin, goals.owner).await,
        versions(goals).await,
        heads(goals).await,
        declarations,
    )
}

/// The cutover is refused whole as a constraint violation naming `refusal`,
/// and leaves every version, head and declaration as it was.
async fn assert_refused_whole(goals: &OldStore, cutover: Cutover, refusal: &str) {
    let before = stored(goals).await;
    let refused = cut_over(goals, cutover).await.expect_err("refused");
    assert!(
        matches!(
            &refused,
            proxiima::MigrationError::SchemaEvolution(
                proxiima_core::StorageError::ConstraintViolation(message)
            ) if message.contains(refusal)
        ),
        "{refused:?}"
    );
    assert_eq!(stored(goals).await, before, "nothing moved");
}

/// #833, `Causa.admitted_placement_keeps_every_read`: a Goal moved whole into
/// a fresh series reads at every version the evidence its source version
/// read, declared by the migrated set, and stays one `InProgress` head.
#[tokio::test]
async fn a_goal_moved_whole_keeps_the_evidence_of_every_version() {
    let goals = started_goal("proxiima_goal_moved_whole", false).await;
    let before = goal_evidence_rows(&goals.admin, goals.owner).await;
    let basis = goals.basis.into_inner();
    let set = goals.created[0].goal_id.into_inner();
    assert_eq!(
        before.iter().map(|row| &row.3).collect::<Vec<_>>(),
        [&vec![(basis, set)], &vec![(basis, set)]],
        "both versions read the set's evidence"
    );
    let engine = cut_over(&goals, to_v2(evolve_whole))
        .await
        .expect("a whole move is admitted");

    let after = goal_evidence_rows(&goals.admin, goals.owner).await;
    let [(set, set_list, false, _), (started, start_list, false, _)] = &after[..] else {
        panic!("two migrated versions: {after:?}");
    };
    assert_eq!((set_list, start_list), (&vec![basis], &vec![]));
    assert!(
        after.iter().all(|row| row.3 == [(basis, *set)]),
        "every version reads the evidence the migrated set declared: {after:?}"
    );
    let heads = heads(&goals).await;
    let [(_, state)] = &heads[..] else {
        panic!("one head: {heads:?}");
    };
    assert_eq!(state, "InProgress");

    let mut read = proxiima_core::verbs::query::QueryRequest::readable();
    read.entity_kind = Some(proxiima_core::EntityKind::Goal);
    read.goal_ids = vec![GoalId::new(*started)];
    let read = engine.query(&goals.authz, &read).await.unwrap();
    let [goal] = &read.goals[..] else {
        panic!("the started version: {read:?}");
    };
    assert_eq!(
        goal.evidence,
        [proxiima_core::DeclaredEvidence {
            memory: goals.basis,
            declared_by: GoalId::new(*set),
        }]
    );
}

/// #833: `MigrationPlacement::NEW` for each version parts the Goal: the start
/// would read no evidence and the set would be a head again. The cutover is
/// refused whole.
#[tokio::test]
async fn parted_goal_versions_are_refused_whole() {
    let goals = started_goal("proxiima_goal_parted", false).await;
    assert_refused_whole(&goals, to_v2(evolve_parted), "whole and in order").await;
}

/// A Goal copied whole into two successor series keeps both: each head is
/// `InProgress` and every version of both reads the evidence.
#[tokio::test]
async fn a_goal_split_whole_keeps_both_successors() {
    let goals = started_goal("proxiima_goal_split_whole", false).await;
    let basis = goals.basis.into_inner();
    drop(
        cut_over(&goals, to_v2(evolve_split_whole))
            .await
            .expect("a whole split is admitted"),
    );
    let heads = heads(&goals).await;
    assert_eq!(heads.len(), 2, "{heads:?}");
    assert!(
        heads.iter().all(|(_, state)| state == "InProgress"),
        "{heads:?}"
    );
    let after = goal_evidence_rows(&goals.admin, goals.owner).await;
    assert_eq!(after.len(), 4, "{after:?}");
    assert!(
        after
            .iter()
            .all(|row| row.3.iter().map(|e| e.0).eq([basis])),
        "{after:?}"
    );
}

/// Two Goals in one series would leave one head: the second Goal's, created
/// after the first was started. The cutover is refused whole.
#[tokio::test]
async fn two_goals_in_one_series_are_refused_whole() {
    let goals = started_goal("proxiima_goal_mixed_series", true).await;
    assert_refused_whole(&goals, to_v2(evolve_whole), "whole and in order").await;
}

/// `Proxiima.Goals.requestReplay`: an edit's key moves with the series of its
/// predecessor, so after a cutover that moves the paused Goal whole into a
/// fresh series the exact retry of the pause replays, and a resume under the
/// same caller key is a different request of this Goal's key.
#[tokio::test]
async fn an_edit_replays_after_its_goal_moves_to_a_new_series() {
    let goals = paused_goals("proxiima_goal_new_series", 1).await;
    let engine = cut_over(&goals, to_v2(evolve_whole))
        .await
        .expect("cutover into new series");
    let [
        (migrated_created, series, _),
        (migrated_paused, paused_series, _),
    ] = versions(&goals).await[..]
    else {
        panic!("two migrated versions");
    };
    assert_eq!(series, paused_series, "one series");
    assert_ne!(series, goals.created[0].goal_handle.into_inner());

    let retried = engine
        .transition_goal(
            &goals.authz,
            &owner_pause(goals.owner, GoalId::new(migrated_created)),
        )
        .await
        .expect("the exact retry replays");
    assert!(retried.idempotent_replay, "{retried:?}");
    assert_eq!(retried.goal_id, GoalId::new(migrated_paused));

    let resumed = engine
        .transition_goal(
            &goals.authz,
            &proxiima_core::GoalTransitionRequest {
                transition: GoalTransitionKind::Resume,
                ..owner_pause(goals.owner, GoalId::new(migrated_paused))
            },
        )
        .await
        .expect_err("the key names the pause of this Goal");
    assert!(
        resumed.to_string().contains(&migrated_paused.to_string()),
        "{resumed}"
    );
}

/// Two Goals paused under one caller key cannot share one series: their
/// edits would claim one replay identity. A merge version by version passes
/// the series check, and the replay declaration's key refuses it whole.
#[tokio::test]
async fn a_cutover_that_merges_two_edits_of_one_key_is_refused_whole() {
    let goals = paused_goals("proxiima_goal_merged_edits", 2).await;
    assert_eq!(
        versions(&goals).await.len(),
        4,
        "two created and two paused versions"
    );
    assert_refused_whole(
        &goals,
        to_v2(evolve_merged_by_version),
        "goal_replay_declaration_edit_key",
    )
    .await;
}

/// `Proxiima.Goals.requestReplay`: an edit's key follows its predecessor
/// through a later step, so after two whole moves the exact retry of a pause
/// still replays instead of pausing again.
#[tokio::test]
async fn an_edit_replays_after_two_whole_moves() {
    let goals = paused_goals("proxiima_goal_two_moves", 1).await;
    drop(
        cut_over(&goals, to_v2(evolve_whole))
            .await
            .expect("step one"),
    );
    let step_one = versions(&goals).await;
    let engine = cut_over(&goals, to_v4()).await.expect("step two");
    let [
        (migrated_created, series, _),
        (migrated_paused, paused_series, _),
    ] = versions(&goals).await[..]
    else {
        panic!("two migrated versions");
    };
    assert_eq!(series, paused_series, "one series");
    assert_ne!(series, step_one[0].1, "step two moved the series");
    assert_ne!(migrated_paused, step_one[1].0, "step two moved the pause");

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

/// A restore of an earlier release's data: the owner's edit declarations
/// stored with a version no verb has anymore, written with the declaration
/// guard off.
async fn stored_by_an_earlier_release(goals: &OldStore) {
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

/// The exact retry of the owner's pause of the migrated created version finds
/// its declaration and is refused as stored by an earlier release: it neither
/// pauses again nor misses the key.
async fn assert_retry_refused_as_an_earlier_releases(
    goals: &OldStore,
    engine: &proxiima_core::Engine,
) {
    let migrated_created: Uuid =
        sqlx::query_scalar("SELECT t FROM proxiima_core.goal WHERE owner_id=$1 AND state='Active'")
            .bind(goals.owner.into_inner())
            .fetch_one(&goals.admin)
            .await
            .unwrap();
    let before = versions(goals).await;
    let refused = engine
        .transition_goal(
            &goals.authz,
            &owner_pause(goals.owner, GoalId::new(migrated_created)),
        )
        .await
        .expect_err("an earlier release's declaration answers only a refusal");
    assert!(refused.to_string().contains("earlier release"), "{refused}");
    assert_eq!(versions(goals).await, before, "no second pause");
}

/// `Proxiima.Goals.requestReplay`: an edit an earlier release declared moves
/// with its predecessor, whose columns say where it hangs, so its key is found
/// after a cutover that moves the Goal into a fresh series.
#[tokio::test]
async fn an_earlier_releases_edit_is_found_after_its_goal_moves_to_a_new_series() {
    let goals = paused_goals("proxiima_goal_earlier_release_new_series", 1).await;
    stored_by_an_earlier_release(&goals).await;
    let engine = cut_over(&goals, to_v2(evolve_whole))
        .await
        .expect("cutover into new series");
    assert_retry_refused_as_an_earlier_releases(&goals, &engine).await;
}

/// The same after two whole moves, which the old body of an earlier
/// release's declaration could not follow.
#[tokio::test]
async fn an_earlier_releases_edit_is_found_after_two_whole_moves() {
    let goals = paused_goals("proxiima_goal_earlier_release_two_moves", 1).await;
    stored_by_an_earlier_release(&goals).await;
    drop(
        cut_over(&goals, to_v2(evolve_whole))
            .await
            .expect("step one"),
    );
    let engine = cut_over(&goals, to_v4()).await.expect("step two");
    assert_retry_refused_as_an_earlier_releases(&goals, &engine).await;
}
