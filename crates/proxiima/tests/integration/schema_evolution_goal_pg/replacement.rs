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
    // The Owner is a person (`insert_owner`), who writes its own Goals: a
    // role on another person's space is held through no stored membership.
    let authz = authenticated_context(AuthzContext::for_subject(
        UserId::new(owner.into_inner()),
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
                transition: GoalTransitionKind::Abandon { note: None },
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

/// The host's own log of the Goal heads a schema evolution moves: one row
/// per move, which storage inserts on the migration transaction, or the
/// evolution refused.
struct HeadLog {
    refuse: bool,
}

/// The table the host records into, the one its participant declares.
const HEAD_LOG: proxiima::StateSurfaceName =
    proxiima::StateSurfaceName::new("public.goal_head_log");

/// What a refusing host tells the migration.
const HEAD_REFUSAL: &str = "the host keeps its log closed to this evolution";

impl proxiima::PgGoalHeadPort for HeadLog {
    fn goal_heads_moved(
        &self,
        step: &proxiima::GoalHeadStep,
    ) -> Result<proxiima::GoalHeadRecording, proxiima::GoalHeadRefusal> {
        if self.refuse {
            return Err(step.refuse(HEAD_REFUSAL));
        }
        let mut recording = proxiima::GoalHeadRecording::new();
        for head in step.moves() {
            let serde_json::Value::Object(row) = serde_json::json!({
                "series": head.series.into_inner(),
                "prior_t": head.prior.map(|v| v.goal.into_inner()),
                "prior_state": head.prior.map(|v| v.state.list_label()),
                "current_t": head.current.map(|v| v.goal.into_inner()),
                "current_state": head.current.map(|v| v.state.list_label()),
                "cause": format!("{:?}", head.cause),
            }) else {
                unreachable!("a JSON object literal");
            };
            recording.row(HEAD_LOG, row);
        }
        Ok(recording)
    }
}

struct HeadHost(Arc<HeadLog>);

#[async_trait::async_trait]
impl proxiima::PgHostStateParticipant for HeadHost {
    fn participant_id(&self) -> proxiima::HostStateParticipantId {
        proxiima::HostStateParticipantId::new("goal-head-log")
    }

    fn declared_tables(&self) -> &'static [proxiima::StateSurfaceName] {
        &[HEAD_LOG]
    }

    fn goal_head_port(&self) -> Option<Arc<dyn proxiima::PgGoalHeadPort>> {
        Some(self.0.clone())
    }

    async fn apply(
        &self,
        _: &mut proxiima::PgHostStateSession<'_, '_>,
        _: &proxiima::HostStateWritePermit,
        _: proxiima::HostStateRequest,
    ) -> Result<proxiima::HostStateReply, proxiima_core::StorageError> {
        Err(proxiima_core::StorageError::Internal(
            "no host-state command here".into(),
        ))
    }
}

/// One logged move: series, prior version and state, current version and
/// state, cause.
type LoggedMove = (
    Uuid,
    Option<Uuid>,
    Option<String>,
    Option<Uuid>,
    Option<String>,
    String,
);

async fn create_head_log(admin: &sqlx::PgPool) {
    sqlx::query(
        "CREATE TABLE public.goal_head_log (
            seq bigserial PRIMARY KEY, series uuid NOT NULL, prior_t uuid, prior_state text,
            current_t uuid, current_state text, cause text NOT NULL)",
    )
    .execute(admin)
    .await
    .unwrap();
    sqlx::query("GRANT ALL ON public.goal_head_log, public.goal_head_log_seq_seq TO PUBLIC")
        .execute(admin)
        .await
        .unwrap();
}

async fn logged_moves(admin: &sqlx::PgPool) -> Vec<LoggedMove> {
    sqlx::query_as(
        "SELECT series, prior_t, prior_state, current_t, current_state, cause
           FROM public.goal_head_log ORDER BY seq",
    )
    .fetch_all(admin)
    .await
    .unwrap()
}

/// Evolve the seeded store with a goal-head port that refuses or not, and
/// read back what it logged.
async fn evolve_with_head_log(
    refuse: bool,
) -> (
    ReplacementFixture,
    sqlx::PgPool,
    Result<(), proxiima::MigrationError>,
    Vec<LoggedMove>,
) {
    let fixture = seed_terminal_goal().await;
    let admin = sqlx::PgPool::connect(&fixture.db.admin_url())
        .await
        .unwrap();
    create_head_log(&admin).await;
    let mut rn = SpiiceRegistry::new();
    register(&mut rn, false).unwrap();
    let rn = rn.try_freeze().unwrap();
    let mut sn = PgSidecarRegistry::new();
    register_core_pg_sidecars(&mut sn);
    AppNewReplacement::register_pg_sidecars(&mut sn);
    let fn_ = sn.freeze_against(&rn).unwrap();
    let pg = fixture
        .pg
        .clone()
        .with_host_state_participant(&HeadHost(Arc::new(HeadLog { refuse })));
    let ran = proxiima::run_core_and_spiice_migrations(&pg, AppNewReplacement::migrators(), &fn_)
        .await
        .map(drop);
    let logged = logged_moves(&admin).await;
    (fixture, admin, ran, logged)
}

// `Proxiima.Goals.headPortCalled`: a replacement that gives the head a new
// id tells the host once, from the head it replaced, in the migration's
// own transaction.
#[tokio::test]
async fn an_identity_replacement_tells_the_host_the_head_it_moved() {
    let (fixture, admin, ran, logged) = evolve_with_head_log(false).await;
    ran.expect("the evolution runs");
    let terminal = assert_replacement_history(
        &admin,
        fixture.owner,
        &fixture.first,
        &fixture.modified,
        &fixture.abandoned,
    )
    .await;
    assert_eq!(
        logged,
        vec![(
            fixture.first.goal_handle.into_inner(),
            Some(fixture.abandoned.goal_id.into_inner()),
            Some("Abandoned".to_owned()),
            Some(terminal.into_inner()),
            Some("Abandoned".to_owned()),
            "Evolution".to_owned(),
        )],
        "one move of the one series, from the replaced head to its successor"
    );
}

/// A port's refusal fails the evolution by name, and nothing of it commits
/// (`Proxiima.Goals.headRefusalAnswer`, its `evolution` row).
#[tokio::test]
async fn a_refusing_head_port_fails_the_evolution_by_name() {
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../../core/tests/ledger_vectors.json"))
            .expect("ledger vectors");
    let rows: Vec<&serde_json::Value> = vectors["Proxiima.Goals.headRefusalAnswer"]
        .as_array()
        .expect("the head refusal table")
        .iter()
        .filter(|row| row["in"] == serde_json::json!(["evolution"]))
        .collect();
    let [row] = rows[..] else {
        panic!("one evolution row: {rows:?}");
    };
    let (fixture, admin, ran, logged) = evolve_with_head_log(true).await;
    let answer = match ran {
        Err(proxiima::MigrationError::SchemaEvolution(proxiima::StorageError::Refused {
            rule: proxiima::StorageRule::GoalHeadRefused,
            detail,
        })) => {
            assert_eq!(detail, HEAD_REFUSAL);
            "rule"
        }
        Err(proxiima::MigrationError::SchemaEvolution(proxiima::StorageError::Internal(_))) => {
            "internal"
        }
        other => panic!("the evolution is refused by the storage rule: {other:?}"),
    };
    assert_eq!(answer, row["out"]);
    assert!(logged.is_empty(), "the host recorded nothing");
    let head: Uuid = sqlx::query_scalar("SELECT t FROM proxiima_core.goal_head WHERE handle = $1")
        .bind(fixture.first.goal_handle.into_inner())
        .fetch_one(&admin)
        .await
        .unwrap();
    assert_eq!(
        head,
        fixture.abandoned.goal_id.into_inner(),
        "the head stays"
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
    /// The witness the engine's constructor issued with it.
    system: proxiima_core::SystemAuthority,
}

/// The registrations of the binary that writes an old store.
#[derive(Clone, Copy)]
struct OldBinary {
    register: fn(&mut SpiiceRegistry) -> Result<(), SpiiceRegistryError>,
    sidecars: fn(&mut PgSidecarRegistry),
    migrator: fn() -> Migrator,
}

/// The Goal spiice on `GoalV1`.
const GOALS_ONLY: OldBinary = OldBinary {
    register: |r| register(r, true),
    sidecars: |r| r.add_goal::<GoalV1>(),
    migrator,
};

/// The Goal spiice on `GoalV1` with its evidence Facts on `BasisV1`.
const GOALS_AND_BASIS: OldBinary = OldBinary {
    register: |r| register_basis(r, true),
    sidecars: |r| {
        r.add_goal::<GoalV1>();
        r.add_fact::<BasisV1>();
    },
    migrator: basis_migrator,
};

async fn old_store(name: &str) -> (OldStore, proxiima_core::Engine) {
    old_store_of(name, GOALS_ONLY).await
}

async fn old_store_of(name: &str, binary: OldBinary) -> (OldStore, proxiima_core::Engine) {
    let db = split_core_db::clone_split_core_db(name)
        .await
        .expect("PG required");
    let platform = db.platform_url().to_owned();
    let mut ro = SpiiceRegistry::new();
    (binary.register)(&mut ro).unwrap();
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
    (binary.sidecars)(&mut so);
    let fo = so.clone().freeze_against(&ro).unwrap();
    proxiima::run_core_and_spiice_migrations(
        &pg,
        vec![NamedMigrator::new(SPIICE, (binary.migrator)())],
        &fo,
    )
    .await
    .unwrap();
    pg.initialize_store_number(0).await.unwrap();
    let owner = OwnerId::new(Uuid::now_v7());
    // The Owner is a person (`insert_owner`), who writes its own Goals: a
    // role on another person's space is held through no stored membership.
    let authz = authenticated_context(AuthzContext::for_subject(
        UserId::new(owner.into_inner()),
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
    let (engine, system) = proxiima_core::Engine::new_with_system_authority_or_panic_for_tests(
        ro,
        Arc::new(old).storage_ports(),
    );
    let store = OldStore {
        db,
        pg,
        admin,
        owner,
        authz,
        basis,
        created: Vec::new(),
        system,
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

/// `GoalV1` to `GoalV2` and `BasisV1` to `BasisV2` through `evolve`, in one
/// evolution (`EV_BASIS`).
fn with_basis(evolve: proxiima::spiice::SchemaMigrationFn) -> Cutover {
    Cutover {
        register: |r| register_basis(r, false),
        sidecars: |r, evolve| {
            r.add_goal::<GoalV2>();
            r.add_fact::<BasisV2>();
            let mut schemas = PgMigrationSchemas::new();
            schemas.add_goal_source::<GoalV1>();
            schemas.add_goal::<GoalV2>();
            schemas.add_fact::<BasisV1>();
            schemas.add_fact::<BasisV2>();
            r.add_evolution(PgSchemaEvolution::new(&EV_BASIS, schemas, evolve));
        },
        evolve,
        migrator: basis_migrator,
    }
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
    cut_over_on(goals, &goals.pg, cutover).await
}

/// The schemas and sidecars the binary after `cutover` serves.
fn registries(cutover: &Cutover) -> (proxiima_core::SpiiceRegistryFrozen, PgSidecarRegistry) {
    let mut rn = SpiiceRegistry::new();
    (cutover.register)(&mut rn).unwrap();
    let rn = rn.try_freeze().unwrap();
    let mut sn = PgSidecarRegistry::new();
    register_core_pg_sidecars(&mut sn);
    (cutover.sidecars)(&mut sn, cutover.evolve);
    (rn, sn)
}

/// The owner's export from the store `goals` holds once `cutover` ran.
async fn exported(goals: &OldStore, cutover: &Cutover) -> Vec<u8> {
    use proxiima_core::storage_ports::OwnerInversePort;
    let (rn, sn) = registries(cutover);
    let store = storage(goals.db.runtime_url(), goals.db.platform_url(), &rn, sn).await;
    let mut bytes = Vec::new();
    store
        .export_owner(
            &proxiima_core::owner_inverse::ExportAuthorization::new_for_tests(
                proxiima_core::owner_inverse::OwnerExportTarget::PersonalOwner {
                    user_id: UserId::new(goals.owner.into_inner()),
                },
            ),
            store.surfaces(),
            &mut bytes,
        )
        .await
        .unwrap();
    bytes
}

/// `stream` imported by an operator into a fresh store of the binary after
/// `cutover`.
async fn import_into_fresh(
    name: &str,
    cutover: &Cutover,
    stream: &[u8],
) -> Result<
    proxiima_core::owner_inverse::OwnerImportReceipt,
    proxiima_core::owner_inverse::OwnerImportError,
> {
    let db = split_core_db::clone_split_core_db(name)
        .await
        .expect("PG required");
    let pg = PgMigrationStorage::connect_with_config(
        db.platform_url(),
        PgPoolConfig::default(),
        PgTuning::default(),
    )
    .await
    .unwrap();
    let (rn, sn) = registries(cutover);
    let fn_ = sn.clone().freeze_against(&rn).unwrap();
    proxiima::run_core_and_spiice_migrations(
        &pg,
        vec![NamedMigrator::new(SPIICE, (cutover.migrator)())],
        &fn_,
    )
    .await
    .unwrap();
    pg.initialize_store_number(0).await.unwrap();
    let store = storage(db.runtime_url(), db.platform_url(), &rn, sn).await;
    let (engine, system) = proxiima_core::Engine::new_with_system_authority_or_panic_for_tests(
        rn,
        Arc::new(store).storage_ports(),
    );
    let operator = AuthzContext::for_system(
        &system,
        proxiima_core::OwnerRoles::empty_for_subject(UserId::new(Uuid::now_v7())),
    );
    engine.import_owner(&operator, &mut { stream }).await
}

/// [`cut_over`] through `pg`, which may carry a host's participant.
async fn cut_over_on(
    goals: &OldStore,
    pg: &PgMigrationStorage,
    cutover: Cutover,
) -> Result<proxiima_core::Engine, proxiima::MigrationError> {
    let (rn, sn) = registries(&cutover);
    let fn_ = sn.clone().freeze_against(&rn).unwrap();
    proxiima::run_core_and_spiice_migrations(
        pg,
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

/// `Proxiima.ForgetRestore.goalMark`: a forgotten Goal moves whole into a new
/// series, stays forgotten there with nothing derived, and comes back.
#[tokio::test]
async fn a_forgotten_goal_moves_forgotten() {
    let (store, engine) = old_store("proxiima_goal_moved_forgotten").await;
    let gone = create(&engine, &store, "gone", Vec::new()).await.goal_id;
    engine
        .transition_goal(
            &store.authz,
            &proxiima_core::GoalTransitionRequest {
                transition: GoalTransitionKind::Abandon { note: None },
                ..owner_pause(store.owner, gone)
            },
        )
        .await
        .unwrap();
    let worked = engine.forgettable_goal(&store.authz, gone).await.unwrap();
    engine
        .forget_goal(&store.authz, &worked.expect("the owner works it"))
        .await
        .unwrap();
    // The one series: its handle, versions, marks, search rows, sketches, jobs.
    let series = async || -> (Uuid, i64, i64, i64, i64, i64) {
        sqlx::query_as(
            "SELECT h.handle, count(*),
                    count(*) FILTER (WHERE g.forgotten_at = h.forgotten_at),
                    count(p.memory_id), count(s.t),
                    (SELECT count(*) FROM proxiima_core.embedding_jobs j
                       JOIN proxiima_core.goal of_job ON of_job.t = j.entity_id
                      WHERE of_job.handle = h.handle)
               FROM proxiima_core.goal_head h
               JOIN proxiima_core.goal g ON g.handle = h.handle
               LEFT JOIN proxiima_core.goal_projection p ON p.memory_id = g.t
               LEFT JOIN proxiima_core.sketch s ON s.t = g.t
              WHERE h.owner_id = $1
              GROUP BY h.handle",
        )
        .bind(store.owner.into_inner())
        .fetch_one(&store.admin)
        .await
        .unwrap()
    };
    let before = series().await;
    assert_eq!(before, (before.0, 2, 2, 0, 0, 0));
    let engine = cut_over(&store, to_v2(evolve_whole))
        .await
        .expect("a whole move is admitted");
    let after = series().await;
    let moved = after.0;
    assert_ne!(moved, before.0);
    assert_eq!(after, (moved, 2, 2, 0, 0, 0));
    let worked = engine
        .forgettable_goal(&store.authz, GoalId::new(moved))
        .await
        .unwrap()
        .expect("the owner works it");
    assert!(engine.restore_goal(&store.authz, &worked).await.unwrap());
    assert_eq!(series().await, (moved, 2, 0, 2, 2, 0));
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

/// What the evidence evolution supplies as a Goal version's evidence pins,
/// given where each pinned memory went: the source's pins.
const KEEP: u8 = 0;
/// The pins whose memory got a new id left out.
const DROP_MOVED: u8 = 1;
/// Each pin re-pointed to its memory's new id.
const REPOINT: u8 = 2;
/// As `REPOINT`, naming a memory that two pinned memories merge into once.
const REPOINT_ONCE: u8 = 3;
/// A version that states nothing given the first pin of the series.
const GAIN: u8 = 4;
/// The pins the other way round.
const REVERSE: u8 = 5;
/// No pin on any version.
const DROP_ALL: u8 = 6;

/// #847: each evidence Fact as its `fate` says, and each Goal version with
/// the pins `PINS` names, retained or, with `MOVE`, moved whole to new
/// admissions in a fresh series.
fn evolve_evidence<const PINS: u8, const MOVE: bool>(
    input: &proxiima::spiice::MigrationInput,
    plan: &mut proxiima::spiice::MigrationPlan,
) -> Result<(), proxiima_core::StorageError> {
    let mut moved = std::collections::HashMap::new();
    let mut merged = None;
    for source in input.memories() {
        let Some(old) = source.payload::<BasisV1>() else {
            continue;
        };
        let payload = BasisV2 {
            key: old.key.clone(),
            fate: old.fate.clone(),
        };
        let target = match old.fate.as_str() {
            "stay" => {
                plan.retain_fact(source, payload)?;
                continue;
            }
            "readmit" => plan.fact(source, payload, MigrationPlacement::NEW, source.pins())?,
            "merge" => match merged {
                Some(target) => target,
                None => *merged.insert(plan.fact(
                    source,
                    payload,
                    MigrationPlacement::NEW,
                    source.pins(),
                )?),
            },
            fate => {
                return Err(proxiima_core::StorageError::Internal(format!(
                    "unknown fate {fate}"
                )));
            }
        };
        plan.map_memory(source, target, &[])?;
        moved.insert(source.id(), target);
    }
    let first = input
        .goals()
        .iter()
        .find_map(|goal| goal.pins().evidence.first().copied());
    let series = plan.new_series();
    for source in input.goals() {
        let mut pins = source.pins();
        let at = |pin: proxiima_core::MemoryId| moved.get(&pin).copied().unwrap_or(pin);
        pins.evidence = match PINS {
            KEEP => pins.evidence,
            DROP_MOVED => pins
                .evidence
                .into_iter()
                .filter(|pin| !moved.contains_key(pin))
                .collect(),
            REPOINT => pins.evidence.into_iter().map(at).collect(),
            REPOINT_ONCE => pins
                .evidence
                .into_iter()
                .map(at)
                .fold(Vec::new(), |mut once, pin| {
                    if !once.contains(&pin) {
                        once.push(pin);
                    }
                    once
                }),
            GAIN => {
                if pins.evidence.is_empty() {
                    first.into_iter().collect()
                } else {
                    pins.evidence
                }
            }
            REVERSE => pins.evidence.into_iter().rev().collect(),
            DROP_ALL => Vec::new(),
            _ => unreachable!("a pin policy above"),
        };
        let placement = if MOVE {
            new_admission_in(series)
        } else {
            MigrationPlacement::RETAIN
        };
        let id = plan.goal(source, v2(source)?, placement, pins)?;
        plan.map_goal(source, id, &[])?;
    }
    Ok(())
}

/// #847's store: Facts the Goal spiice writes, each with the fate the
/// evidence evolution gives it, and one Goal: a set that declares the Facts
/// at `set`, a modify that declares those at `modify` when given, then a
/// start.
async fn evidence_goal(
    name: &str,
    fates: &[&str],
    set: &[usize],
    modify: Option<&[usize]>,
) -> (OldStore, Vec<Uuid>, proxiima_core::Engine) {
    let (mut store, engine) = old_store_of(name, GOALS_AND_BASIS).await;
    // The Owner is a person (`insert_owner`): its own subject ingests.
    let ingest = authenticated_context(AuthzContext::for_subject(
        UserId::new(store.owner.into_inner()),
        AuthPath::HostBearer,
    ));
    let mut facts = Vec::new();
    for (k, fate) in fates.iter().enumerate() {
        let payload = BasisV1 {
            key: k.to_string(),
            fate: (*fate).to_owned(),
        };
        let written = engine
            .ingest_fact(
                &ingest,
                proxiima::FactWrite::new(store.owner, BASIS_FEED, &payload),
            )
            .await
            .unwrap();
        facts.push(written.memory_id);
    }
    let pins = |at: &[usize]| {
        at.iter()
            .map(|k| GoalEvidenceRef::new(facts[*k]))
            .collect::<Vec<_>>()
    };
    let created = create(&engine, &store, "evidence", pins(set)).await;
    let mut prior = created.goal_id;
    store.created.push(created);
    if let Some(modify) = modify {
        let modified = engine
            .modify_goal(
                &store.authz,
                &GoalModifyRequest {
                    prerequisites: None,
                    owner: store.owner,
                    prior_goal_id: prior,
                    replacement: GoalPayloadWrite::from_payload(
                        "goal 2",
                        "body 2",
                        GoalV1 {
                            key: "evidence-2".into(),
                        },
                    )
                    .unwrap(),
                    authorship: GoalAuthorship::User,
                    request_id: IdempotencyKey::new("goal-evidence-modify").unwrap(),
                    author_self_perspective_id: None,
                    evidence: Some(pins(modify)),
                    motivated_by: None,
                },
            )
            .await
            .unwrap();
        prior = modified.goal_id;
        store.created.push(modified);
    }
    let started = engine
        .transition_goal(
            &store.authz,
            &proxiima_core::GoalTransitionRequest {
                transition: GoalTransitionKind::Start,
                request_id: IdempotencyKey::new("goal-evidence-start").unwrap(),
                ..owner_pause(store.owner, prior)
            },
        )
        .await
        .unwrap();
    store.created.push(started);
    let facts = facts
        .into_iter()
        .map(proxiima_core::MemoryId::into_inner)
        .collect();
    (store, facts, engine)
}

/// Each version's stored list, its cleared mark and the handles a read of
/// it shows, in `t` order.
async fn evidence_of(goals: &OldStore) -> Vec<(Vec<Uuid>, bool, Vec<Uuid>)> {
    goal_evidence_rows(&goals.admin, goals.owner)
        .await
        .into_iter()
        .map(|(_, list, cleared, read)| {
            (list, cleared, read.into_iter().map(|(id, _)| id).collect())
        })
        .collect()
}

/// The id the evidence evolution gave the Fact written `k`-th.
async fn evolved_fact(goals: &OldStore, k: usize) -> Uuid {
    sqlx::query_scalar("SELECT t FROM evolution_goal_test.basis_v2 WHERE key=$1")
        .bind(k.to_string())
        .fetch_one(&goals.admin)
        .await
        .unwrap()
}

/// Test 1, the issue: the plan leaves out the pin of a memory that keeps its
/// id (`Causa.EvidencePins.a_pin_whose_memory_stays_is_kept`). The cutover is
/// refused whole, where today every version would read no evidence.
#[tokio::test]
async fn a_pin_whose_memory_stays_is_not_dropped() {
    let goals = started_goal("proxiima_goal_evidence_kept", false).await;
    assert_refused_whole(
        &goals,
        to_v2(evolve_evidence::<DROP_ALL, false>),
        "whose memory keeps its id",
    )
    .await;
}

/// Test 2 (`Causa.EvidencePins.an_emptied_revision_still_revises`): the
/// modify's only pin goes with the memory the evolution gives a new id. The
/// emptied modify is marked cleared, so it and the start read no evidence
/// and the set's evidence does not return.
#[tokio::test]
async fn a_pin_goes_with_its_memory() {
    let (goals, facts, _) = evidence_goal(
        "proxiima_goal_evidence_dropped",
        &["stay", "readmit"],
        &[0],
        Some(&[1]),
    )
    .await;
    let [a, b] = facts[..] else { unreachable!() };
    assert_eq!(
        evidence_of(&goals).await,
        [
            (vec![a], false, vec![a]),
            (vec![b], false, vec![b]),
            (vec![], false, vec![b])
        ]
    );
    cut_over(&goals, with_basis(evolve_evidence::<DROP_MOVED, false>))
        .await
        .expect("a pin whose memory gets a new id may be left out");
    assert_eq!(
        evidence_of(&goals).await,
        [
            (vec![a], false, vec![a]),
            (vec![], true, vec![]),
            (vec![], false, vec![])
        ],
        "no version names the retired id, and the emptied modify still revises"
    );
}

/// Test 2 for a Goal moved whole to new admissions, whose rows the runner
/// inserts instead of rewriting in place: the inserted modify left without a
/// pin is marked cleared too (`Causa.evolvedStoredRow`), so the set's
/// evidence does not return at the modify or the start.
#[tokio::test]
async fn a_moved_version_left_without_a_pin_still_revises() {
    let (goals, facts, _) = evidence_goal(
        "proxiima_goal_evidence_moved_dropped",
        &["stay", "readmit"],
        &[0],
        Some(&[1]),
    )
    .await;
    let a = facts[0];
    let before = versions(&goals).await;
    cut_over(&goals, with_basis(evolve_evidence::<DROP_MOVED, true>))
        .await
        .expect("a Goal moved whole may leave out a pin whose memory gets a new id");
    let after = versions(&goals).await;
    assert!(
        after
            .iter()
            .all(|moved| before.iter().all(|old| old.0 != moved.0)),
        "every version is a new admission: {before:?} {after:?}"
    );
    assert_eq!(
        evidence_of(&goals).await,
        [
            (vec![a], false, vec![a]),
            (vec![], true, vec![]),
            (vec![], false, vec![])
        ],
        "the inserted modify still revises to nothing"
    );
}

/// Test 3 (`Causa.EvidencePins.a_pin_follows_its_memory_to_a_new_id`): the
/// modify's pin re-pointed to the new id is read at the modify and the start,
/// declared by the modify.
#[tokio::test]
async fn a_pin_follows_its_memory_to_a_new_id() {
    let (goals, facts, _) = evidence_goal(
        "proxiima_goal_evidence_repointed",
        &["stay", "readmit"],
        &[0],
        Some(&[1]),
    )
    .await;
    let a = facts[0];
    cut_over(&goals, with_basis(evolve_evidence::<REPOINT, false>))
        .await
        .expect("a pin re-pointed to its memory's new id is admitted");
    let b = evolved_fact(&goals, 1).await;
    assert_ne!(b, facts[1], "the evolution gave the Fact a new id");
    let (set, modify) = (
        goals.created[0].goal_id.into_inner(),
        goals.created[1].goal_id.into_inner(),
    );
    let rows = goal_evidence_rows(&goals.admin, goals.owner).await;
    assert_eq!(
        rows.iter().map(|row| row.3.clone()).collect::<Vec<_>>(),
        [vec![(a, set)], vec![(b, modify)], vec![(b, modify)]]
    );
    assert_eq!(rows[1].1, [b]);
}

/// Test 4 (`Causa.EvidencePins.a_merged_pin_is_named_once`): two evidence
/// Facts merge into one. Both pins re-pointed to it are refused whole, where
/// every read would list it twice; the one pin is admitted and read once.
#[tokio::test]
async fn two_pins_whose_memories_merge_are_named_once() {
    let (goals, _, _) = evidence_goal(
        "proxiima_goal_evidence_merged",
        &["merge", "merge"],
        &[0, 1],
        None,
    )
    .await;
    assert_refused_whole(
        &goals,
        with_basis(evolve_evidence::<REPOINT, false>),
        "twice",
    )
    .await;
    cut_over(&goals, with_basis(evolve_evidence::<REPOINT_ONCE, false>))
        .await
        .expect("the merged memory named once is admitted");
    let m = evolved_fact(&goals, 0).await;
    assert_eq!(
        evidence_of(&goals).await,
        [(vec![m], false, vec![m]), (vec![], false, vec![m])]
    );
}

/// Test 5 (`Causa.EvidencePins.a_pin_left_on_a_retired_id_is_refused`): every
/// source's own pins, with the modify's pin on the id the evolution retires.
/// The evidence check refuses it whole and names the pin, before `finish`
/// would find it dangling.
#[tokio::test]
async fn a_pin_left_on_a_retired_id_is_refused_by_the_evidence_check() {
    let (goals, facts, _) = evidence_goal(
        "proxiima_goal_evidence_retired",
        &["stay", "readmit"],
        &[0],
        Some(&[1]),
    )
    .await;
    let refusal = format!(
        "keeps evidence {} on an id this transaction retires",
        facts[1]
    );
    assert_refused_whole(&goals, with_basis(evolve_evidence::<KEEP, false>), &refusal).await;
}

/// Test 6 (`Causa.EvidencePins.a_silent_version_is_given_no_pin`): the start,
/// which states nothing, is given the set's first pin. Refused whole.
#[tokio::test]
async fn a_version_that_states_nothing_gains_no_pin() {
    let (goals, _, _) = evidence_goal(
        "proxiima_goal_evidence_gained",
        &["stay", "stay"],
        &[0, 1],
        None,
    )
    .await;
    assert_refused_whole(
        &goals,
        with_basis(evolve_evidence::<GAIN, false>),
        "that no pin of its source leads to",
    )
    .await;
}

/// Test 7 (`Causa.EvidencePins.surviving_pins_keep_their_order`): the set's
/// pins the other way round. Refused whole.
#[tokio::test]
async fn surviving_pins_keep_their_order() {
    let (goals, _, _) = evidence_goal(
        "proxiima_goal_evidence_reversed",
        &["stay", "stay"],
        &[0, 1],
        None,
    )
    .await;
    assert_refused_whole(
        &goals,
        with_basis(evolve_evidence::<REVERSE, false>),
        "whose memory keeps its id",
    )
    .await;
}

/// The owner's decision on #847: a pin to an evidence Fact erased before the
/// cutover stays, so its version keeps its admission id. Leaving the pin out
/// is refused by the evidence check; a new admission that names the erased
/// target is refused by the Goal row's pin trigger
/// (`proxiima_core.goal_pin_target_checks`); retaining the version keeps
/// every read.
#[tokio::test]
async fn an_erased_evidence_target_stays_pinned() {
    let (goals, facts, engine) =
        evidence_goal("proxiima_goal_evidence_erased", &["stay"], &[0], None).await;
    let a = facts[0];
    let mut erase = engine.system_unit_of_work(&goals.system).unwrap();
    erase
        .erase_own_series(
            SPIICE,
            goals.owner,
            proxiima::spiice::SeriesSelection::Ids(vec![proxiima_core::MemoryId::new(a)]),
            proxiima::spiice::EraseMode::Erase,
        )
        .await
        .unwrap();
    erase.commit().await.unwrap();
    let erased: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM proxiima_core.erased_pin_target WHERE t=$1)
            AND NOT EXISTS (SELECT 1 FROM proxiima_core.memory_including_forgotten WHERE t=$1)",
    )
    .bind(a)
    .fetch_one(&goals.admin)
    .await
    .unwrap();
    assert!(erased, "the Fact is erased and its pin kept as a witness");
    let before = evidence_of(&goals).await;
    assert_eq!(
        before,
        [(vec![a], false, vec![a]), (vec![], false, vec![a])]
    );

    assert_refused_whole(
        &goals,
        with_basis(evolve_evidence::<DROP_ALL, false>),
        "whose memory keeps its id",
    )
    .await;
    let stored_before = stored(&goals).await;
    let moved = cut_over(&goals, with_basis(evolve_evidence::<KEEP, true>))
        .await
        .expect_err("a new admission naming the erased target is refused");
    assert!(
        format!("{moved:?}").contains(&format!("goal declaration names erased target {a}")),
        "{moved:?}"
    );
    assert_eq!(stored(&goals).await, stored_before, "nothing moved");
    cut_over(&goals, with_basis(evolve_evidence::<KEEP, false>))
        .await
        .expect("the retained version keeps its pin to the erased target");
    assert_eq!(evidence_of(&goals).await, before);
}

/// The open item of #847's plan: a stored version whose list already names a
/// pin twice. No Goal write stores one, but a cutover before this check could
/// (test 4's `[m, m]`), and the testkit writer stands in for it here. The
/// repeat stays as the source has it (`Causa.EvidencePins.a_repeat_the_source_had_stays`):
/// the plan is admitted and every read is the read before.
#[tokio::test]
async fn a_repeat_the_stored_version_already_had_stays() {
    let (goals, facts, _) =
        evidence_goal("proxiima_goal_evidence_repeated", &["stay"], &[], None).await;
    let a = facts[0];
    let mut tx = goals.admin.begin().await.unwrap();
    let twice = proxiima_storage_pg::verbs::goal_timeseries::write_goal(
        &mut tx,
        &goals.owner,
        proxiima_storage_pg::test_fixtures::writer(),
        &proxiima_storage_pg::verbs::goal_timeseries::GoalWriteCommand {
            prerequisite_handles: Vec::new(),
            handle: None,
            schema_id: V1_ID.into(),
            title: "twice".into(),
            text: None,
            state: proxiima_core::verbs::goal_write::GoalState::Active,
            request_id: proxiima_storage_pg::test_fixtures::goal_request_key("goal-evidence-twice"),
            close_fact_t: None,
            motivated_by: Vec::new(),
            dependency_t: Vec::new(),
            evidence_t: vec![a, a],
            evidence_cleared: false,
            mint_write_act: false,
            write_act_t: None,
            parent_handle: None,
        },
        0,
    )
    .await
    .unwrap();
    sqlx::query("INSERT INTO evolution_goal_test.goal_v1 (t, key) VALUES ($1, 'twice')")
        .bind(twice.t)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let before = evidence_of(&goals).await;
    assert!(
        before.contains(&(vec![a, a], false, vec![a, a])),
        "the stored list names the pin twice and a read lists it twice: {before:?}"
    );
    cut_over(&goals, with_basis(evolve_evidence::<KEEP, false>))
        .await
        .expect("a repeat the source already had is admitted");
    assert_eq!(evidence_of(&goals).await, before);
}

/// Each Goal series, as `GoalV2`, moved whole into a fresh series of its own.
fn evolve_each_whole(
    input: &proxiima::spiice::MigrationInput,
    plan: &mut proxiima::spiice::MigrationPlan,
) -> Result<(), proxiima_core::StorageError> {
    let mut moved = std::collections::HashMap::new();
    for source in input.goals() {
        let series = *moved
            .entry(source.series())
            .or_insert_with(|| plan.new_series());
        let id = plan.goal(source, v2(source)?, new_admission_in(series), source.pins())?;
        plan.map_goal(source, id, &[])?;
    }
    Ok(())
}

/// A `GoalV1` Goal under `key` that waits on `prerequisites`.
async fn create_waiting(
    engine: &proxiima_core::Engine,
    store: &OldStore,
    key: &str,
    prerequisites: &[proxiima_core::GoalHandle],
) -> GoalWriteOutcome {
    engine
        .create_goal(
            &store.authz,
            GoalCreateRequest {
                owner: store.owner,
                topology: GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new())
                    .unwrap()
                    .with_prerequisites(
                        proxiima_core::GoalPrerequisites::new(prerequisites.to_vec()).unwrap(),
                    ),
                title: "goal".into(),
                text: "body".into(),
                payload: GoalV1 { key: key.into() },
                request_id: IdempotencyKey::new(format!("goal-waiting-{key}")).unwrap(),
                authorship: GoalAuthorship::User,
                author_self_perspective_id: None,
            },
        )
        .await
        .unwrap()
}

/// What each of the owner's Goal versions waits on, by its series, in `t`
/// order.
async fn prerequisite_rows(goals: &OldStore) -> Vec<(Uuid, Vec<Uuid>)> {
    sqlx::query_as(
        "SELECT handle, prerequisite_handles FROM proxiima_core.goal
          WHERE owner_id=$1 ORDER BY t",
    )
    .bind(goals.owner.into_inner())
    .fetch_all(&goals.admin)
    .await
    .unwrap()
}

/// `Proxiima.Goals.prerequisiteRevision` across a cutover: a prerequisite
/// follows its Goal into the fresh series the cutover moves it to, at every
/// version of the waiting Goal and in the replay declaration of its set, so
/// the waiting Goal still waits on the moved one and starts once it is
/// achieved.
#[tokio::test]
async fn a_prerequisite_follows_its_goal_into_a_new_series() {
    let (mut goals, engine) = old_store("proxiima_goal_prerequisite_moved").await;
    let a = create(&engine, &goals, "a", Vec::new()).await;
    let b = create_waiting(&engine, &goals, "b", &[a.goal_handle]).await;
    engine
        .modify_goal(
            &goals.authz,
            &GoalModifyRequest {
                prerequisites: None,
                owner: goals.owner,
                prior_goal_id: b.goal_id,
                replacement: GoalPayloadWrite::from_payload(
                    "goal",
                    "edited",
                    GoalV1 { key: "b".into() },
                )
                .unwrap(),
                authorship: GoalAuthorship::User,
                request_id: IdempotencyKey::new("goal-waiting-b-edit").unwrap(),
                author_self_perspective_id: None,
                evidence: None,
                motivated_by: None,
            },
        )
        .await
        .unwrap();
    goals.created.extend([a.clone(), b.clone()]);
    let before = prerequisite_rows(&goals).await;
    assert_eq!(
        before.iter().filter(|(_, waits)| !waits.is_empty()).count(),
        2,
        "the set and the edit of b wait on a: {before:?}"
    );

    let engine = cut_over(&goals, to_v2(evolve_each_whole))
        .await
        .expect("a whole move per Goal is admitted");
    let after = prerequisite_rows(&goals).await;
    let [a_series] = after
        .iter()
        .filter(|(_, waits)| waits.is_empty())
        .map(|(series, _)| *series)
        .collect::<Vec<_>>()[..]
    else {
        panic!("one version of a: {after:?}");
    };
    assert_ne!(a_series, a.goal_handle.into_inner(), "a moved: {after:?}");
    let b_rows = after
        .iter()
        .filter(|(series, _)| *series != a_series)
        .collect::<Vec<_>>();
    assert_eq!(b_rows.len(), 2, "{after:?}");
    let b_series = b_rows[0].0;
    assert_ne!(b_series, b.goal_handle.into_inner(), "b moved");
    assert!(
        b_rows
            .iter()
            .all(|(series, waits)| *series == b_series && *waits == [a_series]),
        "every version of b waits on a where it is: {after:?}"
    );
    let declared: serde_json::Value = sqlx::query_scalar(
        "SELECT declaration FROM proxiima_core.goal_replay_declaration
          WHERE owner_id=$1 AND request_id=$2",
    )
    .bind(goals.owner.into_inner())
    .bind("goal-waiting-b")
    .fetch_one(&goals.admin)
    .await
    .unwrap();
    assert_eq!(
        declared.pointer("/draft/topology/prerequisites"),
        Some(&serde_json::json!([a_series])),
        "the set's declaration names where a is: {declared}"
    );

    let mut read = proxiima_core::verbs::query::QueryRequest::readable();
    read.entity_kind = Some(proxiima_core::EntityKind::Goal);
    read.goal_handles = vec![b_series];
    let read = engine.query(&goals.authz, &read).await.unwrap();
    let [b_head] = &read.goals[..] else {
        panic!("b's head: {read:?}");
    };
    assert_eq!(
        b_head.prerequisites,
        [proxiima_core::GoalHandle::new(a_series)]
    );
    assert_eq!(b_head.readiness, proxiima_core::GoalReadiness::Waiting);
}

/// A Goal of another schema, which the cutover does not rewrite, waits on a
/// Goal the cutover moves to a fresh series: the move would strand it, so
/// the cutover is refused whole. Keeping the series admits it, and the
/// waiting Goal still waits on the same series.
#[tokio::test]
async fn a_move_that_strands_an_untouched_dependent_is_refused_whole() {
    let (mut goals, engine) = old_store("proxiima_goal_prerequisite_stranded").await;
    let a = create(&engine, &goals, "a", Vec::new()).await;
    let waiting = engine
        .create_goal(
            &goals.authz,
            GoalCreateRequest {
                owner: goals.owner,
                topology: GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new())
                    .unwrap()
                    .with_prerequisites(
                        proxiima_core::GoalPrerequisites::new(vec![a.goal_handle]).unwrap(),
                    ),
                title: "untouched".into(),
                text: "another schema".into(),
                payload: proxiima_core::SimpleTextGoalV1 {},
                request_id: IdempotencyKey::new("goal-untouched-dependent").unwrap(),
                authorship: GoalAuthorship::User,
                author_self_perspective_id: None,
            },
        )
        .await
        .unwrap();
    goals.created.push(a.clone());
    assert_refused_whole(
        &goals,
        to_v2(evolve_each_whole),
        "a Goal this evolution does not rewrite waits on a Goal series it retires",
    )
    .await;

    drop(
        cut_over(&goals, to_v2(super::evolve))
            .await
            .expect("a cutover that keeps the series is admitted"),
    );
    let waits: Vec<Uuid> =
        sqlx::query_scalar("SELECT prerequisite_handles FROM proxiima_core.goal WHERE t=$1")
            .bind(waiting.goal_id.into_inner())
            .fetch_one(&goals.admin)
            .await
            .unwrap();
    assert_eq!(waits, [a.goal_handle.into_inner()]);
}

/// Each Goal series, as `GoalV2`, copied whole into two fresh series.
fn evolve_split_each(
    input: &proxiima::spiice::MigrationInput,
    plan: &mut proxiima::spiice::MigrationPlan,
) -> Result<(), proxiima_core::StorageError> {
    let mut parts = std::collections::HashMap::new();
    for source in input.goals() {
        let (left, right) = *parts
            .entry(source.series())
            .or_insert_with(|| (plan.new_series(), plan.new_series()));
        let primary = plan.goal(source, v2(source)?, new_admission_in(left), source.pins())?;
        let copy = plan.goal(source, v2(source)?, new_admission_in(right), source.pins())?;
        plan.map_goal(source, primary, &[copy])?;
    }
    Ok(())
}

/// A Goal split into two series leaves its waiting Goal no series to wait
/// on that the plan can prove, and a merge of a Goal with the Goal waiting
/// on it would merge two lists: both cutovers are refused whole.
#[tokio::test]
async fn a_split_or_merged_prerequisite_is_refused_whole() {
    for (name, evolve, refusal) in [
        (
            "proxiima_goal_prerequisite_split",
            evolve_split_each as proxiima::spiice::SchemaMigrationFn,
            "which this evolution splits into several series",
        ),
        (
            "proxiima_goal_prerequisite_merged",
            evolve_merged_by_version,
            "cannot merge Goal versions that wait on different prerequisites",
        ),
    ] {
        let (mut goals, engine) = old_store(name).await;
        let a = create(&engine, &goals, "a", Vec::new()).await;
        let b = create_waiting(&engine, &goals, "b", &[a.goal_handle]).await;
        goals.created.extend([a, b]);
        assert_refused_whole(&goals, to_v2(evolve), refusal).await;
    }
}

/// A `GoalV1` Goal under `key`, achieved with the note `shipped`.
async fn create_achieved(
    engine: &proxiima_core::Engine,
    store: &OldStore,
    key: &str,
) -> GoalWriteOutcome {
    let set = create(engine, store, key, Vec::new()).await;
    engine
        .mark_goal_achieved(
            &store.authz,
            &achieve_with(store, set.goal_id, key, "shipped"),
        )
        .await
        .unwrap()
}

/// The owner's achieve of `prior` under `key`'s achieve key, noted `note`.
fn achieve_with(
    store: &OldStore,
    prior: GoalId,
    key: &str,
    note: &str,
) -> proxiima_core::GoalMarkAchievedRequest {
    proxiima_core::GoalMarkAchievedRequest {
        owner: store.owner,
        prior_goal_id: prior,
        authorship: GoalAuthorship::User,
        request_id: IdempotencyKey::new(format!("goal-achieve-{key}")).unwrap(),
        evidence: Vec::new(),
        note: Some(proxiima_core::GoalNote::new(note).unwrap()),
        author_self_perspective_id: None,
    }
}

/// A `GoalV1` Goal under `key` that follows up `follows`.
async fn create_following(
    engine: &proxiima_core::Engine,
    store: &OldStore,
    key: &str,
    follows: Option<proxiima_core::GoalHandle>,
) -> GoalWriteOutcome {
    engine
        .create_goal(
            &store.authz,
            GoalCreateRequest {
                owner: store.owner,
                topology: GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new())
                    .unwrap()
                    .with_follows(follows),
                title: "goal".into(),
                text: "body".into(),
                payload: GoalV1 { key: key.into() },
                request_id: IdempotencyKey::new(format!("goal-following-{key}")).unwrap(),
                authorship: GoalAuthorship::User,
                author_self_perspective_id: None,
            },
        )
        .await
        .unwrap()
}

/// Each of the owner's Goal versions in `t` order: its `t`, series, stored
/// change kind and note, and the series it follows up.
async fn follow_rows(
    goals: &OldStore,
) -> Vec<(Uuid, Uuid, Option<String>, Option<String>, Option<Uuid>)> {
    sqlx::query_as(
        "SELECT t, handle, change_kind::text, change_note, follows_handle
           FROM proxiima_core.goal WHERE owner_id=$1 ORDER BY t",
    )
    .bind(goals.owner.into_inner())
    .fetch_all(&goals.admin)
    .await
    .unwrap()
}

/// `Proxiima.Goals.followRevision` across a cutover: a follow-up follows its
/// Goal into the fresh series the cutover moves it to, at every version and
/// in its set's replay declaration, both through the one mapping of the
/// step, so the follow-up still reads as following it. Each version keeps
/// the change it stored, and the achieve's exact retry still replays once
/// while a changed note under its key does not.
#[tokio::test]
async fn a_follow_up_follows_its_goal_into_a_new_series() {
    let (mut goals, engine) = old_store("proxiima_goal_follow_moved").await;
    let a = create_achieved(&engine, &goals, "a").await;
    let b = create_following(&engine, &goals, "b", Some(a.goal_handle)).await;
    goals.created.extend([a.clone(), b.clone()]);

    let engine = cut_over(&goals, to_v2(evolve_each_whole))
        .await
        .expect("a whole move per Goal is admitted");
    let rows = follow_rows(&goals).await;
    let [
        (a_set, a_series, Some(set_kind), None, None),
        (a_achieved, achieved_series, Some(achieve_kind), Some(note), None),
        (b_set, b_series, Some(b_kind), None, Some(followed)),
    ] = &rows[..]
    else {
        panic!("a's set and achieve, then b's set: {rows:?}");
    };
    assert_eq!(
        (set_kind.as_str(), achieve_kind.as_str(), b_kind.as_str()),
        ("set", "achieve", "set")
    );
    assert_eq!(note, "shipped");
    assert_eq!(a_series, achieved_series);
    assert_ne!(*a_series, a.goal_handle.into_inner(), "a moved");
    assert_ne!(*b_series, b.goal_handle.into_inner(), "b moved");
    assert_eq!(followed, a_series, "b follows a where it is");
    let declared: serde_json::Value = sqlx::query_scalar(
        "SELECT declaration FROM proxiima_core.goal_replay_declaration
          WHERE owner_id=$1 AND request_id=$2",
    )
    .bind(goals.owner.into_inner())
    .bind("goal-following-b")
    .fetch_one(&goals.admin)
    .await
    .unwrap();
    assert_eq!(
        declared.pointer("/draft/topology/follows"),
        Some(&serde_json::json!(a_series)),
        "the set's declaration names what its row names: {declared}"
    );
    let mut read = proxiima_core::verbs::query::QueryRequest::readable();
    read.entity_kind = Some(proxiima_core::EntityKind::Goal);
    read.goal_handles = vec![*b_series];
    let read = engine.query(&goals.authz, &read).await.unwrap();
    let [b_head] = &read.goals[..] else {
        panic!("b's head: {read:?}");
    };
    assert_eq!(b_head.id, GoalId::new(*b_set));
    assert_eq!(
        b_head.follows,
        Some(proxiima_core::GoalHandle::new(*a_series))
    );

    let retried = engine
        .mark_goal_achieved(
            &goals.authz,
            &achieve_with(&goals, GoalId::new(*a_set), "a", "shipped"),
        )
        .await
        .expect("the exact retry replays");
    assert!(retried.idempotent_replay, "{retried:?}");
    assert_eq!(retried.goal_id, GoalId::new(*a_achieved));
    engine
        .mark_goal_achieved(
            &goals.authz,
            &achieve_with(&goals, GoalId::new(*a_set), "a", "other"),
        )
        .await
        .expect_err("a changed note under the key is another request");
    assert_eq!(follow_rows(&goals).await, rows, "nothing written");
}

/// A Goal of another schema, which the cutover does not rewrite, follows
/// up a Goal the cutover moves to a fresh series: the move would strand it,
/// so the cutover is refused whole. Keeping the series admits it, and the
/// follow-up still follows up the same series.
#[tokio::test]
async fn a_move_that_strands_an_untouched_follow_up_is_refused_whole() {
    let (mut goals, engine) = old_store("proxiima_goal_follow_stranded").await;
    let a = create_achieved(&engine, &goals, "a").await;
    let follow_up = engine
        .create_goal(
            &goals.authz,
            GoalCreateRequest {
                owner: goals.owner,
                topology: GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new())
                    .unwrap()
                    .with_follows(Some(a.goal_handle)),
                title: "untouched".into(),
                text: "another schema".into(),
                payload: proxiima_core::SimpleTextGoalV1 {},
                request_id: IdempotencyKey::new("goal-untouched-follow-up").unwrap(),
                authorship: GoalAuthorship::User,
                author_self_perspective_id: None,
            },
        )
        .await
        .unwrap();
    goals.created.push(a.clone());
    assert_refused_whole(
        &goals,
        to_v2(evolve_each_whole),
        "a Goal follows up a series this evolution retires",
    )
    .await;

    drop(
        cut_over(&goals, to_v2(super::evolve))
            .await
            .expect("a cutover that keeps the series is admitted"),
    );
    let follows: Option<Uuid> =
        sqlx::query_scalar("SELECT follows_handle FROM proxiima_core.goal WHERE t=$1")
            .bind(follow_up.goal_id.into_inner())
            .fetch_one(&goals.admin)
            .await
            .unwrap();
    assert_eq!(follows, Some(a.goal_handle.into_inner()));
}

/// Each Goal series moved whole, but the Goals keyed `b` and `c` merged
/// into one fresh series, version for version.
fn evolve_b_and_c_merged(
    input: &proxiima::spiice::MigrationInput,
    plan: &mut proxiima::spiice::MigrationPlan,
) -> Result<(), proxiima_core::StorageError> {
    evolve_merged(input, plan, ["b", "c"])
}

fn evolve_a_and_b_merged(
    input: &proxiima::spiice::MigrationInput,
    plan: &mut proxiima::spiice::MigrationPlan,
) -> Result<(), proxiima_core::StorageError> {
    evolve_merged(input, plan, ["a", "b"])
}

/// The Goals keyed `merging` merged version by version into one fresh
/// series; every other Goal moved whole into a fresh series of its own.
fn evolve_merged(
    input: &proxiima::spiice::MigrationInput,
    plan: &mut proxiima::spiice::MigrationPlan,
    merging: [&str; 2],
) -> Result<(), proxiima_core::StorageError> {
    let mut moved = std::collections::HashMap::new();
    let merged_series = plan.new_series();
    let mut merged = Vec::<GoalId>::new();
    let mut merged_seen = std::collections::HashMap::<Uuid, usize>::new();
    for source in input.goals() {
        let key = source
            .payload::<GoalV1>()
            .ok_or_else(|| proxiima_core::StorageError::Internal("missing GoalV1".into()))?
            .key
            .clone();
        if merging.contains(&key.as_str()) {
            let k = merged_seen.entry(source.series()).or_default();
            let id = if let Some(id) = merged.get(*k) {
                *id
            } else {
                let id = plan.goal(
                    source,
                    v2(source)?,
                    new_admission_in(merged_series),
                    source.pins(),
                )?;
                merged.push(id);
                id
            };
            *k += 1;
            plan.map_goal(source, id, &[])?;
        } else {
            let series = *moved
                .entry(source.series())
                .or_insert_with(|| plan.new_series());
            let id = plan.goal(source, v2(source)?, new_admission_in(series), source.pins())?;
            plan.map_goal(source, id, &[])?;
        }
    }
    Ok(())
}

/// A followed Goal split into two series leaves its follow-up no series the
/// plan can prove, and a merge of two Goals that follow up different Goals
/// would merge two links: both cutovers are refused whole.
#[tokio::test]
async fn a_split_or_merged_follow_up_is_refused_whole() {
    for (name, evolve, refusal) in [
        (
            "proxiima_goal_follow_split",
            evolve_split_each as proxiima::spiice::SchemaMigrationFn,
            "which this evolution splits into several series",
        ),
        (
            "proxiima_goal_follow_merged",
            evolve_b_and_c_merged,
            "cannot merge Goal versions that follow up different Goals",
        ),
    ] {
        let (mut goals, engine) = old_store(name).await;
        let a = create_achieved(&engine, &goals, "a").await;
        let b = create_following(&engine, &goals, "b", Some(a.goal_handle)).await;
        let c = create_following(&engine, &goals, "c", None).await;
        goals.created.extend([a, b, c]);
        assert_refused_whole(&goals, to_v2(evolve), refusal).await;
    }
}

/// The series the version a request wrote is in after the cutover.
async fn series_of_request(goals: &OldStore, request: &str) -> Uuid {
    sqlx::query_scalar(
        "SELECT g.handle FROM proxiima_core.goal_replay_declaration d
           JOIN proxiima_core.goal g ON g.t = d.goal_t
          WHERE d.owner_id=$1 AND d.request_id=$2",
    )
    .bind(goals.owner.into_inner())
    .bind(request)
    .fetch_one(&goals.admin)
    .await
    .unwrap()
}

/// The set of `c`, waiting on `prerequisites`, as the cutover's `GoalV2`.
fn waiting_c_v2(goals: &OldStore, prerequisites: &[Uuid]) -> GoalCreateRequest<GoalV2> {
    GoalCreateRequest {
        owner: goals.owner,
        topology: GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new())
            .unwrap()
            .with_prerequisites(
                proxiima_core::GoalPrerequisites::new(
                    prerequisites
                        .iter()
                        .copied()
                        .map(proxiima_core::GoalHandle::new)
                        .collect(),
                )
                .unwrap(),
            ),
        title: "goal".into(),
        text: "body".into(),
        payload: GoalV2 {
            key: "c".into(),
            label: "v2".into(),
        },
        request_id: IdempotencyKey::new("goal-waiting-c").unwrap(),
        authorship: GoalAuthorship::User,
        author_self_perspective_id: None,
    }
}

/// Two Goals another waits on, with an unrelated one between them in its
/// list, merge into one series: the waiting Goal's row and its set's replay
/// declaration both name the merged series once, in its first place, and
/// the unrelated one after it. The exact retry of the set replays; the same
/// series in another order is another request.
#[tokio::test]
async fn a_merged_prerequisite_is_named_once_in_row_and_replay() {
    let (mut goals, engine) = old_store("proxiima_goal_prerequisite_merged_once").await;
    let a = create(&engine, &goals, "a", Vec::new()).await;
    let u = create(&engine, &goals, "u", Vec::new()).await;
    let b = create(&engine, &goals, "b", Vec::new()).await;
    let c = create_waiting(
        &engine,
        &goals,
        "c",
        &[a.goal_handle, u.goal_handle, b.goal_handle],
    )
    .await;
    goals.created.extend([a, u, b, c]);

    let engine = cut_over(&goals, to_v2(evolve_a_and_b_merged))
        .await
        .expect("merging two Goals another waits on is admitted");
    let merged = series_of_request(&goals, "goal-new-series-create-a").await;
    assert_eq!(
        merged,
        series_of_request(&goals, "goal-new-series-create-b").await
    );
    let u_series = series_of_request(&goals, "goal-new-series-create-u").await;
    let c_series = series_of_request(&goals, "goal-waiting-c").await;
    let rows = prerequisite_rows(&goals).await;
    assert!(
        rows.contains(&(c_series, vec![merged, u_series])),
        "the row names the merged series once, first: {rows:?}"
    );
    let declared: serde_json::Value = sqlx::query_scalar(
        "SELECT declaration FROM proxiima_core.goal_replay_declaration
          WHERE owner_id=$1 AND request_id=$2",
    )
    .bind(goals.owner.into_inner())
    .bind("goal-waiting-c")
    .fetch_one(&goals.admin)
    .await
    .unwrap();
    assert_eq!(
        declared.pointer("/draft/topology/prerequisites"),
        Some(&serde_json::json!([merged, u_series])),
        "the set's declaration names what its row names: {declared}"
    );

    let retried = engine
        .create_goal(&goals.authz, waiting_c_v2(&goals, &[merged, u_series]))
        .await
        .expect("the exact retry replays");
    assert!(retried.idempotent_replay, "{retried:?}");
    assert_eq!(retried.goal_handle.into_inner(), c_series);
    engine
        .create_goal(&goals.authz, waiting_c_v2(&goals, &[u_series, merged]))
        .await
        .expect_err("another order under the key is another request");
    assert_eq!(prerequisite_rows(&goals).await, rows, "nothing written");
}

/// How each of two Goals is closed or paused before a merge: a pause with
/// its disposition and reason, or an abandon with its note.
#[derive(Clone, Copy)]
enum Ending {
    Pause(PendingWork, &'static str),
    Abandon(&'static str),
}

/// Two `GoalV1` Goals, each set and then ended as `endings` says, each under
/// its own keys.
async fn two_ended(name: &str, endings: [Ending; 2]) -> OldStore {
    let (mut store, engine) = old_store(name).await;
    for (n, ending) in endings.into_iter().enumerate() {
        let outcome = create(&engine, &store, &n.to_string(), Vec::new()).await;
        let transition = match ending {
            Ending::Pause(pending, reason) => GoalTransitionKind::Pause {
                pending,
                reason: proxiima_core::PauseReason::new(reason).unwrap(),
            },
            Ending::Abandon(note) => GoalTransitionKind::Abandon {
                note: Some(proxiima_core::GoalNote::new(note).unwrap()),
            },
        };
        engine
            .transition_goal(
                &store.authz,
                &proxiima_core::GoalTransitionRequest {
                    transition,
                    request_id: IdempotencyKey::new(format!("goal-ended-{n}")).unwrap(),
                    ..owner_pause(store.owner, outcome.goal_id)
                },
            )
            .await
            .unwrap();
        store.created.push(outcome);
    }
    store
}

/// `Proxiima.Goals.changeRecord` across a merge: a target keeps one stored
/// change, so a merge whose contributors stored different ones is refused
/// whole, whether they differ in a pause's reason or disposition, in an
/// abandon's note, or one is unrecorded. Contributors that stored the same
/// change, the control, merge and the target keeps it.
#[tokio::test]
async fn a_merge_of_different_recorded_changes_is_refused_whole() {
    let refusal = "cannot merge Goal versions that record different changes";
    let waiting = Ending::Pause(PendingWork::Keep, "waiting");
    for (name, endings) in [
        (
            "proxiima_goal_change_merge_reason",
            [waiting, Ending::Pause(PendingWork::Keep, "blocked")],
        ),
        (
            "proxiima_goal_change_merge_pending",
            [waiting, Ending::Pause(PendingWork::Discard, "waiting")],
        ),
        (
            "proxiima_goal_change_merge_note",
            [Ending::Abandon("done"), Ending::Abandon("dropped")],
        ),
    ] {
        let goals = two_ended(name, endings).await;
        assert_refused_whole(&goals, to_v2(evolve_merged_by_version), refusal).await;
    }

    // One contributor's pause is unrecorded, as an earlier release stored it.
    let goals = two_ended("proxiima_goal_change_merge_unrecorded", [waiting, waiting]).await;
    let mut tx = goals.admin.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role = replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    let blanked = sqlx::query(
        "UPDATE proxiima_core.goal
            SET change_kind = NULL, change_pending = NULL, change_reason = NULL
          WHERE handle = $1 AND change_kind = 'pause'",
    )
    .bind(goals.created[1].goal_handle.into_inner())
    .execute(&mut *tx)
    .await
    .unwrap();
    assert_eq!(blanked.rows_affected(), 1, "the second Goal's pause");
    tx.commit().await.unwrap();
    assert_refused_whole(&goals, to_v2(evolve_merged_by_version), refusal).await;

    let goals = two_ended("proxiima_goal_change_merge_same", [waiting, waiting]).await;
    drop(
        cut_over(&goals, to_v2(evolve_merged_by_version))
            .await
            .expect("the same stored change merges"),
    );
    let changes: Vec<(Option<String>, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT change_kind::text, change_pending::text, change_reason
           FROM proxiima_core.goal WHERE owner_id = $1 ORDER BY t",
    )
    .bind(goals.owner.into_inner())
    .fetch_all(&goals.admin)
    .await
    .unwrap();
    let pause = (
        Some("pause".to_owned()),
        Some("keep".to_owned()),
        Some("waiting".to_owned()),
    );
    assert_eq!(changes, [(Some("set".to_owned()), None, None), pause]);
}

/// A one-version Goal and the store's head log, for a cutover through
/// `MigrationPlacement::NEW`.
async fn one_version_goal(name: &str) -> OldStore {
    let (mut store, engine) = old_store(name).await;
    let set = create(&engine, &store, "moved", Vec::new()).await;
    store.created.push(set);
    create_head_log(&store.admin).await;
    store
}

fn with_head_log(store: &OldStore, refuse: bool) -> PgMigrationStorage {
    store
        .pg
        .clone()
        .with_host_state_participant(&HeadHost(Arc::new(HeadLog { refuse })))
}

// `Proxiima.Goals.headMoveShape`: `MigrationPlacement::NEW` retires the
// source series and starts a target one; the host hears both, the source's
// removal from the head it had before the source rows went.
#[tokio::test]
async fn a_new_series_placement_tells_the_host_both_series() {
    let store = one_version_goal("proxiima_goal_head_new_series").await;
    let source = &store.created[0];
    drop(
        cut_over_on(&store, &with_head_log(&store, false), to_v2(evolve_parted))
            .await
            .expect("a one-version Goal moves into a new series"),
    );
    let [(target_t, target, state)] = &versions(&store).await[..] else {
        panic!("one migrated version");
    };
    assert_ne!(*target, source.goal_handle.into_inner());
    let mut expected = vec![
        (
            source.goal_handle.into_inner(),
            Some(source.goal_id.into_inner()),
            Some("Active".to_owned()),
            None,
            None,
            "Evolution".to_owned(),
        ),
        (
            *target,
            None,
            None,
            Some(*target_t),
            Some(state.clone()),
            "Evolution".to_owned(),
        ),
    ];
    expected.sort_by_key(|row| row.0);
    assert_eq!(logged_moves(&store.admin).await, expected);
}

#[tokio::test]
async fn a_failing_port_keeps_a_new_series_placement_from_committing() {
    let store = one_version_goal("proxiima_goal_head_new_series_refused").await;
    let before = stored(&store).await;
    assert!(
        cut_over_on(&store, &with_head_log(&store, true), to_v2(evolve_parted))
            .await
            .is_err()
    );
    assert!(logged_moves(&store.admin).await.is_empty());
    assert_eq!(stored(&store).await, before, "nothing moved");
}

/// Without a port an evolution keeps no note of heads, so a migration role
/// that may not create temporary tables still evolves; with one, the note
/// needs them and the cutover is refused whole.
#[tokio::test]
async fn an_evolution_without_a_port_needs_no_temporary_table() {
    let store = one_version_goal("proxiima_goal_head_no_temp").await;
    let migrator = sqlx::PgPool::connect(store.db.platform_url())
        .await
        .unwrap();
    let role: String = sqlx::query_scalar("SELECT current_user::text")
        .fetch_one(&migrator)
        .await
        .unwrap();
    let mut revoke = proxiima_core::SqlText::new("REVOKE TEMPORARY ON DATABASE ");
    revoke
        .push_ident(&proxiima_core::PgIdent::name(store.db.name()).expect("a generated name"))
        .push(" FROM PUBLIC, ")
        .push_ident(&proxiima_core::PgIdent::name(&role).expect("a generated role"));
    sqlx::query(revoke.into_sql_str())
        .execute(&store.admin)
        .await
        .unwrap();
    let (superuser, temporary): (bool, bool) = sqlx::query_as(
        "SELECT r.rolsuper, has_database_privilege(current_database(), 'TEMPORARY')
           FROM pg_roles r WHERE r.rolname = current_user",
    )
    .fetch_one(&migrator)
    .await
    .unwrap();
    migrator.close().await;
    assert!(!superuser && !temporary, "the migration role has no TEMP");

    let before = stored(&store).await;
    assert!(
        cut_over_on(&store, &with_head_log(&store, false), to_v2(evolve_parted))
            .await
            .is_err(),
        "a port's note needs a temporary table"
    );
    assert_eq!(stored(&store).await, before, "nothing moved");
    drop(
        cut_over(&store, to_v2(evolve_parted))
            .await
            .expect("no port, no temporary table"),
    );
    assert_ne!(stored(&store).await, before);
}

/// A set Goal of the old store, Active and with nothing to wait on: Ready.
async fn ready_goal(name: &str) -> (OldStore, GoalWriteOutcome) {
    let (mut goals, engine) = old_store(name).await;
    let goal = create(&engine, &goals, "a", Vec::new()).await;
    goals.created.push(goal.clone());
    (goals, goal)
}

/// A host's own owner transaction on the runtime role, as
/// [`proxiima::host::goal_readiness`] reads on it, and its backend.
async fn host_transaction(
    goals: &OldStore,
    runtime: &sqlx::PgPool,
) -> (sqlx::Transaction<'static, Postgres>, i32) {
    let scope = goals.authz.owner_scope().expect("owner scope");
    let mut tx = proxiima::testkit::begin_owner_transaction(runtime, scope)
        .await
        .unwrap();
    let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    (tx, pid)
}

/// The held readiness of `goal` on `tx`, through the host's public route.
async fn held(
    goals: &OldStore,
    tx: &mut sqlx::Transaction<'static, Postgres>,
    goal: proxiima_core::GoalHandle,
) -> Option<proxiima::host::GoalHeadReadiness> {
    proxiima::host::goal_readiness(tx, &goals.owner, goal)
        .await
        .unwrap()
}

/// Whether backend `pid` waits on a lock. A barrier on PostgreSQL's own lock
/// table, polled without a timer; the deadline only fails a wait that never
/// comes.
async fn waits(admin: &sqlx::PgPool, pid: i32) {
    tokio::time::timeout(std::time::Duration::from_mins(1), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE pid = $1 AND NOT granted)",
            )
            .bind(pid)
            .fetch_one(admin)
            .await
            .unwrap();
            if waiting {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the backend waits on a lock");
}

/// The readiness of every current head of the owner, read fresh.
async fn fresh_heads(
    goals: &OldStore,
    runtime: &sqlx::PgPool,
) -> Vec<(Uuid, Option<proxiima::host::GoalHeadReadiness>)> {
    let (mut tx, _) = host_transaction(goals, runtime).await;
    let handles: Vec<Uuid> =
        sqlx::query_scalar("SELECT handle FROM proxiima_core.goal_head ORDER BY handle")
            .fetch_all(&mut *tx)
            .await
            .unwrap();
    let mut heads = Vec::new();
    for handle in handles {
        let read = held(goals, &mut tx, proxiima_core::GoalHandle::new(handle)).await;
        heads.push((handle, read));
    }
    tx.rollback().await.unwrap();
    heads
}

/// A host holds a Goal's readiness on its transaction, then a one-version
/// `MigrationPlacement::NEW` cutover retires that Goal's series. The
/// cutover cannot commit while the read holds the head: it rolls back and
/// is refused once its attempts run out, and the held head is still the
/// head. Once the host's transaction ends, by commit or by rollback, the
/// cutover commits; the old series then reads as no Goal, and its successor
/// head reads Ready.
#[tokio::test]
async fn a_held_readiness_keeps_its_head_from_a_cutover_until_it_ends() {
    for commit in [true, false] {
        let (goals, goal) = ready_goal(if commit {
            "proxiima_goal_ready_cutover_commit"
        } else {
            "proxiima_goal_ready_cutover_rollback"
        })
        .await;
        let runtime = sqlx::PgPool::connect(goals.db.runtime_url()).await.unwrap();
        let (mut tx, _) = host_transaction(&goals, &runtime).await;
        let ready = held(&goals, &mut tx, goal.goal_handle)
            .await
            .expect("the owner's Goal");
        assert_eq!(ready.head, goal.goal_id);
        assert_eq!(ready.readiness, proxiima_core::GoalReadiness::Ready);

        let refused = cut_over(&goals, to_v2(evolve_parted)).await;
        assert!(
            matches!(
                refused,
                Err(proxiima::MigrationError::SchemaEvolution(
                    proxiima_core::StorageError::Retryable(_)
                ))
            ),
            "the cutover does not commit while the read holds the head: {:?}",
            refused.as_ref().map(|_| ())
        );
        let head: Uuid =
            sqlx::query_scalar("SELECT t FROM proxiima_core.goal_head WHERE handle = $1")
                .bind(goal.goal_handle.into_inner())
                .fetch_one(&goals.admin)
                .await
                .unwrap();
        assert_eq!(head, goal.goal_id.into_inner(), "the held head is the head");

        if commit {
            tx.commit().await.unwrap();
        } else {
            tx.rollback().await.unwrap();
        }
        cut_over(&goals, to_v2(evolve_parted))
            .await
            .expect("the cutover commits once the host's transaction ends");
        let heads = fresh_heads(&goals, &runtime).await;
        let [(successor, Some(read))] = &heads[..] else {
            panic!("one successor head: {heads:?}");
        };
        assert_ne!(
            *successor,
            goal.goal_handle.into_inner(),
            "the series moved"
        );
        assert_eq!(read.readiness, proxiima_core::GoalReadiness::Ready);
        let (mut tx, _) = host_transaction(&goals, &runtime).await;
        assert_eq!(
            held(&goals, &mut tx, goal.goal_handle).await,
            None,
            "the retired series is no Goal"
        );
        tx.rollback().await.unwrap();
        runtime.close().await;
    }
}

/// The cutover goes first and is parked inside its transaction, at its
/// first Goal write, by a gate trigger. A host's readiness read of the Goal
/// it retires waits for it, and once the cutover commits reads no Goal: it
/// never answers the retired head as Ready.
#[tokio::test]
async fn a_readiness_read_behind_a_cutover_reads_no_retired_head() {
    const GATE: i64 = 2_026_121_400_890;
    let (goals, goal) = ready_goal("proxiima_goal_ready_behind_cutover").await;
    let runtime = sqlx::PgPool::connect(goals.db.runtime_url()).await.unwrap();
    let mut gate = proxiima_core::SqlText::new(
        "CREATE FUNCTION public.cutover_gate() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN PERFORM pg_advisory_xact_lock_shared(",
    );
    gate.push_i64(GATE);
    gate.push(
        "); RETURN NEW; END $$;
         CREATE TRIGGER a0_cutover_gate BEFORE INSERT ON proxiima_core.goal
         FOR EACH ROW EXECUTE FUNCTION public.cutover_gate();",
    );
    sqlx::raw_sql(gate).execute(&goals.admin).await.unwrap();
    let mut holder = goals.admin.acquire().await.unwrap();
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(GATE)
        .execute(&mut *holder)
        .await
        .unwrap();
    let evolver: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await
        .unwrap();

    let cutover = cut_over(&goals, to_v2(evolve_parted));
    tokio::pin!(cutover);
    tokio::select! {
        biased;
        done = &mut cutover => panic!("the cutover passed its gate: {:?}", done.map(|_| ())),
        () = async {
            tokio::time::timeout(std::time::Duration::from_mins(1), async {
                loop {
                    let parked: bool = sqlx::query_scalar(
                        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                                         WHERE $1 = ANY(pg_blocking_pids(pid)))",
                    )
                    .bind(evolver)
                    .fetch_one(&goals.admin)
                    .await
                    .unwrap();
                    if parked {
                        return;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the cutover reaches its gate");
        } => {}
    }
    let (mut tx, reader) = host_transaction(&goals, &runtime).await;
    let read = {
        let reading = held(&goals, &mut tx, goal.goal_handle);
        tokio::pin!(reading);
        tokio::select! {
            biased;
            read = &mut reading => panic!("the read answered under the parked cutover: {read:?}"),
            () = waits(&goals.admin, reader) => {}
        }
        sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(GATE)
            .execute(&mut *holder)
            .await
            .unwrap();
        drop(holder);
        let (migrated, read) = tokio::join!(&mut cutover, &mut reading);
        migrated.expect("the cutover commits");
        read
    };
    assert_eq!(read, None, "the retired series reads as no Goal");
    tx.rollback().await.unwrap();
    runtime.close().await;
}

/// A write of a core Goal that names the spiice Goal `a` as a relation: a
/// Goal of a schema no cutover of the spiice rewrites.
#[derive(Clone, Copy, Debug)]
enum Naming {
    /// A set that waits on `a`.
    SetWaiting,
    /// A set that follows up `a`, which is Achieved.
    SetFollowing,
    /// A modify of a core Goal that comes to wait on `a`.
    ModifyWaiting,
}

impl Naming {
    const fn name(self) -> &'static str {
        match self {
            Self::SetWaiting => "set_waiting",
            Self::SetFollowing => "set_following",
            Self::ModifyWaiting => "modify_waiting",
        }
    }

    /// The refusal of a cutover that would retire `a` under the committed
    /// write.
    const fn stranding(self) -> &'static str {
        match self {
            Self::SetWaiting | Self::ModifyWaiting => {
                "a Goal this evolution does not rewrite waits on a Goal series it retires"
            }
            Self::SetFollowing => "a Goal follows up a series this evolution retires",
        }
    }
}

/// An old store with the spiice Goal `a` and, for a modify, the core Goal
/// it revises.
struct Named {
    goals: OldStore,
    engine: proxiima_core::Engine,
    a: GoalWriteOutcome,
    prior: Option<GoalWriteOutcome>,
}

async fn named(naming: Naming, name: &str) -> Named {
    let (mut goals, engine) = old_store(name).await;
    let a = match naming {
        Naming::SetFollowing => create_achieved(&engine, &goals, "a").await,
        Naming::SetWaiting | Naming::ModifyWaiting => {
            create(&engine, &goals, "a", Vec::new()).await
        }
    };
    goals.created.push(a.clone());
    let prior = match naming {
        Naming::ModifyWaiting => Some(
            engine
                .create_goal(
                    &goals.authz,
                    GoalCreateRequest {
                        owner: goals.owner,
                        topology: GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new())
                            .unwrap(),
                        title: "core".into(),
                        text: "another schema".into(),
                        payload: proxiima_core::SimpleTextGoalV1 {},
                        request_id: IdempotencyKey::new("goal-core-prior").unwrap(),
                        authorship: GoalAuthorship::User,
                        author_self_perspective_id: None,
                    },
                )
                .await
                .unwrap(),
        ),
        Naming::SetWaiting | Naming::SetFollowing => None,
    };
    Named {
        goals,
        engine,
        a,
        prior,
    }
}

impl Named {
    /// The write, through the engine's public verbs.
    async fn name_a(&self, naming: Naming) -> Result<GoalWriteOutcome, String> {
        let goals = &self.goals;
        let a = self.a.goal_handle;
        let written = match (naming, &self.prior) {
            (Naming::SetWaiting | Naming::SetFollowing, _) => {
                let topology = GoalTopologyWrite::new(
                    Vec::new(),
                    Vec::new(),
                    vec![GoalEvidenceRef::new(goals.basis)],
                )
                .unwrap();
                let topology = match naming {
                    Naming::SetFollowing => topology.with_follows(Some(a)),
                    Naming::SetWaiting | Naming::ModifyWaiting => topology.with_prerequisites(
                        proxiima_core::GoalPrerequisites::new(vec![a]).unwrap(),
                    ),
                };
                self.engine
                    .create_goal(
                        &goals.authz,
                        GoalCreateRequest {
                            owner: goals.owner,
                            topology,
                            title: "core".into(),
                            text: "names a".into(),
                            payload: proxiima_core::SimpleTextGoalV1 {},
                            request_id: IdempotencyKey::new("goal-core-names-a").unwrap(),
                            authorship: GoalAuthorship::User,
                            author_self_perspective_id: None,
                        },
                    )
                    .await
            }
            (Naming::ModifyWaiting, prior) => {
                self.engine
                    .modify_goal(
                        &goals.authz,
                        &GoalModifyRequest {
                            prerequisites: Some(
                                proxiima_core::GoalPrerequisites::new(vec![a]).unwrap(),
                            ),
                            owner: goals.owner,
                            prior_goal_id: prior.as_ref().expect("a prior").goal_id,
                            replacement: GoalPayloadWrite::from_payload(
                                "core",
                                "waits on a",
                                proxiima_core::SimpleTextGoalV1 {},
                            )
                            .unwrap(),
                            authorship: GoalAuthorship::User,
                            request_id: IdempotencyKey::new("goal-core-modify-a").unwrap(),
                            author_self_perspective_id: None,
                            evidence: None,
                            motivated_by: None,
                        },
                    )
                    .await
            }
        };
        written.map_err(|error| format!("{error:?}"))
    }

    /// A version lock the write takes after it admitted `a`: the set's
    /// evidence, the modify's prior.
    fn parked_on(&self) -> Uuid {
        self.prior
            .as_ref()
            .map_or(self.goals.basis.into_inner(), |prior| {
                prior.goal_id.into_inner()
            })
    }

    /// The owner's Goal versions that name `a`'s series while it has no
    /// head.
    async fn stranded(&self) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM proxiima_core.goal g
              WHERE ($1 = ANY(g.prerequisite_handles) OR g.follows_handle = $1)
                AND NOT EXISTS (SELECT 1 FROM proxiima_core.goal_head h WHERE h.handle = $1)",
        )
        .bind(self.a.goal_handle.into_inner())
        .fetch_one(&self.goals.admin)
        .await
        .unwrap()
    }
}

/// The backend that waits on a lock `holder` holds, polled on PostgreSQL's
/// own lock table without a timer; the deadline only fails a wait that never
/// comes.
async fn parked_behind(admin: &sqlx::PgPool, holder: i32) -> i32 {
    tokio::time::timeout(std::time::Duration::from_mins(1), async {
        loop {
            let waiter: Option<i32> = sqlx::query_scalar(
                "SELECT pid FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid)) LIMIT 1",
            )
            .bind(holder)
            .fetch_optional(admin)
            .await
            .unwrap();
            if let Some(waiter) = waiter {
                return waiter;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("a backend waits on the holder")
}

/// Whether a backend other than `except` waits on a lock.
async fn another_waits(admin: &sqlx::PgPool, except: i32) {
    tokio::time::timeout(std::time::Duration::from_mins(1), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE pid <> $1 AND NOT granted)",
            )
            .bind(except)
            .fetch_one(admin)
            .await
            .unwrap();
            if waiting {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("another backend waits on a lock");
}

/// The write goes first: it admits `a` and is parked on a version lock it
/// takes after its admission. A cutover that moves `a` to a fresh series
/// cannot commit past it; once the write commits, the cutover sees the
/// committed relation and is refused whole, and `a` keeps its series.
async fn admitted_before_a_cutover(naming: Naming) {
    {
        let named = named(
            naming,
            &format!("proxiima_goal_named_before_cutover_{}", naming.name()),
        )
        .await;
        let admin = &named.goals.admin;
        let mut park = admin.begin().await.unwrap();
        sqlx::query(
            "SELECT pg_advisory_xact_lock(hashtextextended('proxiima-forget:' || $1::text, 0))",
        )
        .bind(named.parked_on())
        .execute(&mut *park)
        .await
        .unwrap();
        let parker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *park)
            .await
            .unwrap();
        let write = named.name_a(naming);
        tokio::pin!(write);
        tokio::select! {
            biased;
            done = &mut write => panic!("{naming:?}: the write passed its park: {done:?}"),
            _ = parked_behind(admin, parker) => {}
        }
        let refused = cut_over(&named.goals, to_v2(evolve_each_whole)).await;
        assert!(
            matches!(
                refused,
                Err(proxiima::MigrationError::SchemaEvolution(
                    proxiima_core::StorageError::Retryable(_)
                ))
            ),
            "{naming:?}: the cutover does not commit past the admitted write: {:?}",
            refused.as_ref().map(|_| ())
        );
        park.commit().await.unwrap();
        write.await.expect("the write commits");
        assert_eq!(named.stranded().await, 0, "{naming:?}");
        assert_refused_whole(&named.goals, to_v2(evolve_each_whole), naming.stranding()).await;
    }
}

/// The cutover goes first and is parked inside its transaction, at its
/// first Goal write, by a gate trigger. A write that names `a` waits for it,
/// and once the cutover commits is refused: nothing is left naming the
/// series the cutover retired.
async fn named_behind_a_cutover(naming: Naming) {
    const GATE: i64 = 2_026_121_500_890;
    {
        let named = named(
            naming,
            &format!("proxiima_goal_named_behind_cutover_{}", naming.name()),
        )
        .await;
        let admin = &named.goals.admin;
        let mut gate = proxiima_core::SqlText::new(
            "CREATE FUNCTION public.cutover_gate() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN PERFORM pg_advisory_xact_lock_shared(",
        );
        gate.push_i64(GATE);
        gate.push(
            "); RETURN NEW; END $$;
             CREATE TRIGGER a0_cutover_gate BEFORE INSERT ON proxiima_core.goal
             FOR EACH ROW EXECUTE FUNCTION public.cutover_gate();",
        );
        sqlx::raw_sql(gate).execute(admin).await.unwrap();
        let mut holder = admin.acquire().await.unwrap();
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(GATE)
            .execute(&mut *holder)
            .await
            .unwrap();
        let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *holder)
            .await
            .unwrap();
        let cutover = cut_over(&named.goals, to_v2(evolve_each_whole));
        tokio::pin!(cutover);
        let evolver = tokio::select! {
            biased;
            done = &mut cutover => panic!("{naming:?}: the cutover passed its gate: {:?}", done.map(|_| ())),
            evolver = parked_behind(admin, holder_pid) => evolver,
        };
        let write = named.name_a(naming);
        tokio::pin!(write);
        tokio::select! {
            biased;
            done = &mut write => panic!("{naming:?}: the write answered under the parked cutover: {done:?}"),
            () = another_waits(admin, evolver) => {}
        }
        sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(GATE)
            .execute(&mut *holder)
            .await
            .unwrap();
        drop(holder);
        let (migrated, written) = tokio::join!(&mut cutover, &mut write);
        drop(migrated.expect("the cutover commits"));
        assert!(
            written.is_err(),
            "{naming:?}: the write is refused: {written:?}"
        );
        assert_eq!(named.stranded().await, 0, "{naming:?}");
    }
}

#[tokio::test]
async fn a_prerequisite_set_before_a_cutover_keeps_its_series() {
    Box::pin(admitted_before_a_cutover(Naming::SetWaiting)).await;
}

#[tokio::test]
async fn a_follow_up_set_before_a_cutover_keeps_its_series() {
    Box::pin(admitted_before_a_cutover(Naming::SetFollowing)).await;
}

#[tokio::test]
async fn a_prerequisite_modified_before_a_cutover_keeps_its_series() {
    Box::pin(admitted_before_a_cutover(Naming::ModifyWaiting)).await;
}

#[tokio::test]
async fn a_prerequisite_set_behind_a_cutover_is_refused() {
    Box::pin(named_behind_a_cutover(Naming::SetWaiting)).await;
}

#[tokio::test]
async fn a_follow_up_set_behind_a_cutover_is_refused() {
    Box::pin(named_behind_a_cutover(Naming::SetFollowing)).await;
}

#[tokio::test]
async fn a_prerequisite_modified_behind_a_cutover_is_refused() {
    Box::pin(named_behind_a_cutover(Naming::ModifyWaiting)).await;
}

/// Each Goal kept in place as `GoalV2`, every root after the first given
/// the first as its parent.
fn evolve_adopting(
    input: &proxiima::spiice::MigrationInput,
    plan: &mut proxiima::spiice::MigrationPlan,
) -> Result<(), proxiima_core::StorageError> {
    let mut first = None;
    for source in input.goals() {
        let mut pins = source.pins();
        match first {
            None => first = Some(source.series()),
            Some(parent) if parent != source.series() => pins.parent_handle = Some(parent),
            Some(_) => {}
        }
        let id = plan.goal(source, v2(source)?, MigrationPlacement::RETAIN, pins)?;
        plan.map_goal(source, id, &[])?;
    }
    Ok(())
}

/// Two independent Active roots, each one recorded set.
async fn two_roots(name: &str) -> OldStore {
    let (mut goals, engine) = old_store(name).await;
    for key in ["first", "second"] {
        let created = create(&engine, &goals, key, Vec::new()).await;
        goals.created.push(created);
    }
    goals
}

/// `Proxiima.Goals.parentRevision` across a cutover: a step that gives one of
/// two independent roots the other as its parent leaves a recorded set with
/// a parent, which no write stores and an import of the store's export
/// refuses (`crate::verbs::goal_write::prerequisites::owner_history_refusal`
/// judges both). It is refused whole: every version, head and declaration
/// stays, and the host is told nothing.
#[tokio::test]
async fn a_cutover_that_gives_a_set_a_parent_is_refused_whole() {
    let goals = two_roots("proxiima_goal_adopted_root").await;
    create_head_log(&goals.admin).await;
    let pg = goals
        .pg
        .clone()
        .with_host_state_participant(&HeadHost(Arc::new(HeadLog { refuse: false })));
    let before = stored(&goals).await;
    let refused = cut_over_on(&goals, &pg, to_v2(evolve_adopting))
        .await
        .expect_err("refused");
    assert!(
        matches!(
            &refused,
            proxiima::MigrationError::SchemaEvolution(
                proxiima_core::StorageError::ConstraintViolation(message)
            ) if message.contains(
                "a Goal version that records a set names no parent and a decomposed child names its parent"
            )
        ),
        "{refused:?}"
    );
    assert_eq!(stored(&goals).await, before, "nothing moved");
    assert!(
        logged_moves(&goals.admin).await.is_empty(),
        "the host is told nothing"
    );
}

/// What an evolution commits, an export carries to another store of the
/// same binary: a started Goal and a paused one, each moved whole into a
/// fresh series with its recorded changes, import whole.
#[tokio::test]
async fn an_evolved_store_exports_what_another_store_imports() {
    let goals = started_goal("proxiima_goal_evolved_round_trip_a", true).await;
    cut_over(&goals, to_v2(evolve_each_whole))
        .await
        .expect("the evolution runs");
    let stream = exported(&goals, &to_v2(evolve_each_whole)).await;
    let receipt = import_into_fresh(
        "proxiima_goal_evolved_round_trip_b",
        &to_v2(evolve_each_whole),
        &stream,
    )
    .await
    .expect("the evolved history imports");
    assert_eq!(receipt.owner, goals.owner);
}

/// A root decomposed into the two [`CHILD_KEYS`] children, and `waiter`, set
/// waiting on the first child and then edited to wait on nothing.
async fn once_waited_on_child(name: &str) -> OldStore {
    let (mut goals, engine) = old_store(name).await;
    let root = create(&engine, &goals, "root", Vec::new()).await;
    let children = engine
        .decompose_goal(
            &goals.authz,
            &decomposition(
                goals.owner,
                root.goal_id,
                &GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new()).unwrap(),
                |key| GoalV1 { key: key.into() },
            ),
        )
        .await
        .unwrap()
        .children;
    let waiter = create_waiting(
        &engine,
        &goals,
        "waiter",
        &[children[0].outcome.goal_handle],
    )
    .await;
    engine
        .modify_goal(
            &goals.authz,
            &GoalModifyRequest {
                prerequisites: Some(proxiima_core::GoalPrerequisites::default()),
                owner: goals.owner,
                prior_goal_id: waiter.goal_id,
                replacement: GoalPayloadWrite::from_payload(
                    "goal",
                    "body",
                    GoalV1 {
                        key: "waiter".into(),
                    },
                )
                .unwrap(),
                authorship: GoalAuthorship::User,
                request_id: IdempotencyKey::new("goal-waiter-cleared").unwrap(),
                author_self_perspective_id: None,
                evidence: None,
                motivated_by: None,
            },
        )
        .await
        .unwrap();
    goals.created.push(root);
    goals.created.push(waiter);
    goals
}

/// The key a `GoalV1` source carries.
fn key_of(source: &proxiima::spiice::MigrationGoal) -> &str {
    &source.payload::<GoalV1>().expect("a GoalV1 source").key
}

/// Each version retained, every version of the first child moved under the
/// series whose versions carry `parent`.
fn first_child_under(
    input: &proxiima::spiice::MigrationInput,
    plan: &mut proxiima::spiice::MigrationPlan,
    parent: &str,
) -> Result<(), proxiima_core::StorageError> {
    let parent = input
        .goals()
        .iter()
        .find(|source| key_of(source) == parent)
        .map(proxiima::spiice::MigrationGoal::series);
    for source in input.goals() {
        let mut pins = source.pins();
        if key_of(source) == CHILD_KEYS[0] {
            pins.parent_handle = parent;
        }
        let id = plan.goal(source, v2(source)?, MigrationPlacement::RETAIN, pins)?;
        plan.map_goal(source, id, &[])?;
    }
    Ok(())
}

fn evolve_child_under_waiter(
    input: &proxiima::spiice::MigrationInput,
    plan: &mut proxiima::spiice::MigrationPlan,
) -> Result<(), proxiima_core::StorageError> {
    first_child_under(input, plan, "waiter")
}

fn evolve_child_under_sibling(
    input: &proxiima::spiice::MigrationInput,
    plan: &mut proxiima::spiice::MigrationPlan,
) -> Result<(), proxiima_core::StorageError> {
    first_child_under(input, plan, CHILD_KEYS[1])
}

/// `Proxiima.Goals.prerequisiteRelationAdmitted` across a cutover: a step
/// that moves a child under `waiter`, which waited on it at its set and
/// cleared that list since, leaves a version waiting on its own descendant,
/// which no write stores and an import of the store's export refuses
/// (`crate::verbs::goal_write::prerequisites::owner_history_refusal` judges
/// both), though every head is admitted. It is refused whole: every version,
/// head and declaration stays, and the host is told nothing. The same child
/// moved under its sibling, which never waited on it, evolves.
#[tokio::test]
async fn a_cutover_that_moves_a_goal_under_one_that_waited_on_it_is_refused_whole() {
    let goals = once_waited_on_child("proxiima_goal_child_under_waiter").await;
    create_head_log(&goals.admin).await;
    let pg = goals
        .pg
        .clone()
        .with_host_state_participant(&HeadHost(Arc::new(HeadLog { refuse: false })));
    let before = stored(&goals).await;
    let refused = cut_over_on(&goals, &pg, to_v2(evolve_child_under_waiter))
        .await
        .expect_err("refused");
    assert!(
        matches!(
            &refused,
            proxiima::MigrationError::SchemaEvolution(
                proxiima_core::StorageError::ConstraintViolation(message)
            ) if message.contains("a goal cannot wait on its own descendant")
        ),
        "{refused:?}"
    );
    assert_eq!(stored(&goals).await, before, "nothing moved");
    assert!(
        logged_moves(&goals.admin).await.is_empty(),
        "the host is told nothing"
    );

    let control = once_waited_on_child("proxiima_goal_child_under_sibling").await;
    cut_over(&control, to_v2(evolve_child_under_sibling))
        .await
        .expect("a move under the sibling evolves");
}

/// A root decomposed into the two [`CHILD_KEYS`] children; `closer`, set and
/// achieved; `follower`, set following up `closer` and achieved; and the
/// first child, edited to wait on `follower`, started and achieved.
async fn child_achieved_after_a_follow_up(name: &str) -> OldStore {
    let (mut goals, engine) = old_store(name).await;
    let root = create(&engine, &goals, "root", Vec::new()).await;
    let children = engine
        .decompose_goal(
            &goals.authz,
            &decomposition(
                goals.owner,
                root.goal_id,
                &GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new()).unwrap(),
                |key| GoalV1 { key: key.into() },
            ),
        )
        .await
        .unwrap()
        .children;
    let closer = create_achieved(&engine, &goals, "closer").await;
    let follower = engine
        .create_goal(
            &goals.authz,
            GoalCreateRequest {
                owner: goals.owner,
                topology: GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new())
                    .unwrap()
                    .with_follows(Some(closer.goal_handle)),
                title: "goal".into(),
                text: "body".into(),
                payload: GoalV1 {
                    key: "follower".into(),
                },
                request_id: IdempotencyKey::new("goal-follower").unwrap(),
                authorship: GoalAuthorship::User,
                author_self_perspective_id: None,
            },
        )
        .await
        .unwrap();
    let follower = engine
        .mark_goal_achieved(
            &goals.authz,
            &achieve_with(&goals, follower.goal_id, "follower", "shipped"),
        )
        .await
        .unwrap();
    let waiting = engine
        .modify_goal(
            &goals.authz,
            &GoalModifyRequest {
                prerequisites: Some(
                    proxiima_core::GoalPrerequisites::new(vec![follower.goal_handle]).unwrap(),
                ),
                owner: goals.owner,
                prior_goal_id: children[0].outcome.goal_id,
                replacement: GoalPayloadWrite::from_payload(
                    "goal",
                    "body",
                    GoalV1 {
                        key: CHILD_KEYS[0].into(),
                    },
                )
                .unwrap(),
                authorship: GoalAuthorship::User,
                request_id: IdempotencyKey::new("goal-child-waits").unwrap(),
                author_self_perspective_id: None,
                evidence: None,
                motivated_by: None,
            },
        )
        .await
        .unwrap();
    let started = engine
        .transition_goal(
            &goals.authz,
            &proxiima_core::GoalTransitionRequest {
                transition: GoalTransitionKind::Start,
                request_id: IdempotencyKey::new("goal-child-start").unwrap(),
                ..owner_pause(goals.owner, waiting.goal_id)
            },
        )
        .await
        .unwrap();
    engine
        .mark_goal_achieved(
            &goals.authz,
            &achieve_with(&goals, started.goal_id, CHILD_KEYS[0], "done"),
        )
        .await
        .unwrap();
    goals.created.push(root);
    goals.created.push(closer);
    goals.created.push(follower);
    goals
}

fn evolve_child_under_closer(
    input: &proxiima::spiice::MigrationInput,
    plan: &mut proxiima::spiice::MigrationPlan,
) -> Result<(), proxiima_core::StorageError> {
    first_child_under(input, plan, "closer")
}

/// The order the writes committed in across a cutover: a step that moves
/// the achieved first child under `closer` claims the child closed before
/// `closer` was achieved (`Causa.GoalForestInv.noOpenUnderClosed`), but the
/// child waited on and started on `follower`, set after `closer` was
/// achieved (`Proxiima.Goals.followDeclarable`). Every head is admitted and
/// each series is born after its parent and what it follows up; it is
/// refused whole, every version, head and declaration stays, and the host is
/// told nothing. The same child moved under its open sibling evolves.
#[tokio::test]
async fn a_cutover_that_closes_a_parent_before_its_child_is_refused_whole() {
    let goals = child_achieved_after_a_follow_up("proxiima_goal_child_under_closer").await;
    create_head_log(&goals.admin).await;
    let pg = goals
        .pg
        .clone()
        .with_host_state_participant(&HeadHost(Arc::new(HeadLog { refuse: false })));
    let before = stored(&goals).await;
    let refused = cut_over_on(&goals, &pg, to_v2(evolve_child_under_closer))
        .await
        .expect_err("refused");
    assert!(
        matches!(
            &refused,
            proxiima::MigrationError::SchemaEvolution(
                proxiima_core::StorageError::ConstraintViolation(message)
            ) if message.contains(
                "a Goal version comes after every version its relations required before it"
            )
        ),
        "{refused:?}"
    );
    assert_eq!(stored(&goals).await, before, "nothing moved");
    assert!(
        logged_moves(&goals.admin).await.is_empty(),
        "the host is told nothing"
    );

    let control =
        child_achieved_after_a_follow_up("proxiima_goal_achieved_child_under_sibling").await;
    cut_over(&control, to_v2(evolve_child_under_sibling))
        .await
        .expect("a move under the sibling evolves");
}

/// A root decomposed into the two [`CHILD_KEYS`] children; `closer`, set and
/// achieved; `follower`, set following up `closer` and edited to wait on the
/// first child, which is then abandoned.
async fn child_waited_on_by_a_follow_up(name: &str) -> OldStore {
    let (mut goals, engine) = old_store(name).await;
    let root = create(&engine, &goals, "root", Vec::new()).await;
    let children = engine
        .decompose_goal(
            &goals.authz,
            &decomposition(
                goals.owner,
                root.goal_id,
                &GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new()).unwrap(),
                |key| GoalV1 { key: key.into() },
            ),
        )
        .await
        .unwrap()
        .children;
    let closer = create_achieved(&engine, &goals, "closer").await;
    let follower = engine
        .create_goal(
            &goals.authz,
            GoalCreateRequest {
                owner: goals.owner,
                topology: GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new())
                    .unwrap()
                    .with_follows(Some(closer.goal_handle)),
                title: "goal".into(),
                text: "body".into(),
                payload: GoalV1 {
                    key: "follower".into(),
                },
                request_id: IdempotencyKey::new("goal-follower").unwrap(),
                authorship: GoalAuthorship::User,
                author_self_perspective_id: None,
            },
        )
        .await
        .unwrap();
    let follower = engine
        .modify_goal(
            &goals.authz,
            &GoalModifyRequest {
                prerequisites: Some(
                    proxiima_core::GoalPrerequisites::new(vec![children[0].outcome.goal_handle])
                        .unwrap(),
                ),
                owner: goals.owner,
                prior_goal_id: follower.goal_id,
                replacement: GoalPayloadWrite::from_payload(
                    "goal",
                    "body",
                    GoalV1 {
                        key: "follower".into(),
                    },
                )
                .unwrap(),
                authorship: GoalAuthorship::User,
                request_id: IdempotencyKey::new("goal-follower-waits").unwrap(),
                author_self_perspective_id: None,
                evidence: None,
                motivated_by: None,
            },
        )
        .await
        .unwrap();
    engine
        .transition_goal(
            &goals.authz,
            &proxiima_core::GoalTransitionRequest {
                transition: GoalTransitionKind::Abandon { note: None },
                request_id: IdempotencyKey::new("goal-child-abandon").unwrap(),
                ..owner_pause(goals.owner, children[0].outcome.goal_id)
            },
        )
        .await
        .unwrap();
    goals.created.push(root);
    goals.created.push(closer);
    goals.created.push(follower);
    goals
}

/// An edit reads what it declares after the version it revises committed
/// (`Proxiima.Goals.prerequisiteDeclarable`). A step that moves the
/// abandoned first child under `closer` claims it closed before `closer` was
/// achieved (`Causa.GoalForestInv.noOpenUnderClosed`), but `follower`, set
/// after that achieve, was edited to wait on it, which reads it not
/// Abandoned. It is refused whole and the host is told nothing; the same
/// child moved under its open sibling evolves.
#[tokio::test]
async fn a_cutover_that_closes_a_wait_before_its_edit_is_refused_whole() {
    let goals = child_waited_on_by_a_follow_up("proxiima_goal_wait_under_closer").await;
    create_head_log(&goals.admin).await;
    let pg = goals
        .pg
        .clone()
        .with_host_state_participant(&HeadHost(Arc::new(HeadLog { refuse: false })));
    let before = stored(&goals).await;
    let refused = cut_over_on(&goals, &pg, to_v2(evolve_child_under_closer))
        .await
        .expect_err("refused");
    assert!(
        matches!(
            &refused,
            proxiima::MigrationError::SchemaEvolution(
                proxiima_core::StorageError::ConstraintViolation(message)
            ) if message.contains(
                "a Goal version comes after every version its relations required before it"
            )
        ),
        "{refused:?}"
    );
    assert_eq!(stored(&goals).await, before, "nothing moved");
    assert!(
        logged_moves(&goals.admin).await.is_empty(),
        "the host is told nothing"
    );

    let control = child_waited_on_by_a_follow_up("proxiima_goal_wait_under_sibling").await;
    cut_over(&control, to_v2(evolve_child_under_sibling))
        .await
        .expect("a move under the sibling evolves");
}

/// The owner's edit of `prior`, keyed `request`, to `GoalV1 { key }`
/// waiting on `waits_on`.
async fn edit_waiting(
    engine: &proxiima_core::Engine,
    goals: &OldStore,
    prior: GoalId,
    (key, request): (&str, &str),
    waits_on: Vec<proxiima_core::GoalHandle>,
) -> GoalWriteOutcome {
    engine
        .modify_goal(
            &goals.authz,
            &GoalModifyRequest {
                prerequisites: Some(proxiima_core::GoalPrerequisites::new(waits_on).unwrap()),
                owner: goals.owner,
                prior_goal_id: prior,
                replacement: GoalPayloadWrite::from_payload(
                    "goal",
                    "body",
                    GoalV1 { key: key.into() },
                )
                .unwrap(),
                authorship: GoalAuthorship::User,
                request_id: IdempotencyKey::new(request).unwrap(),
                author_self_perspective_id: None,
                evidence: None,
                motivated_by: None,
            },
        )
        .await
        .unwrap()
}

/// `holder` edited to wait on `middle`, `middle` edited to wait on the first
/// of a root's two [`CHILD_KEYS`] children, `pin` set pinning both edits,
/// and both edited since to wait on `pin`.
async fn waits_pinned_past_a_child(name: &str) -> OldStore {
    let (mut goals, engine) = old_store(name).await;
    let holder = create(&engine, &goals, "holder", Vec::new()).await;
    let middle = create(&engine, &goals, "middle", Vec::new()).await;
    let root = create(&engine, &goals, "root", Vec::new()).await;
    let children = engine
        .decompose_goal(
            &goals.authz,
            &decomposition(
                goals.owner,
                root.goal_id,
                &GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new()).unwrap(),
                |key| GoalV1 { key: key.into() },
            ),
        )
        .await
        .unwrap()
        .children;
    let held = edit_waiting(
        &engine,
        &goals,
        holder.goal_id,
        ("holder", "goal-holder-waits"),
        vec![middle.goal_handle],
    )
    .await;
    let waiting = edit_waiting(
        &engine,
        &goals,
        middle.goal_id,
        ("middle", "goal-middle-waits"),
        vec![children[0].outcome.goal_handle],
    )
    .await;
    let pins = [held.goal_id, waiting.goal_id]
        .into_iter()
        .map(proxiima_core::verbs::goal_write::GoalDependencyRef::new)
        .collect();
    let pin = engine
        .create_goal(
            &goals.authz,
            GoalCreateRequest {
                owner: goals.owner,
                topology: GoalTopologyWrite::new(Vec::new(), pins, Vec::new()).unwrap(),
                title: "goal".into(),
                text: "body".into(),
                payload: GoalV1 { key: "pin".into() },
                request_id: IdempotencyKey::new("goal-pin").unwrap(),
                authorship: GoalAuthorship::User,
                author_self_perspective_id: None,
            },
        )
        .await
        .unwrap();
    for (prior, key) in [(held.goal_id, "holder"), (waiting.goal_id, "middle")] {
        edit_waiting(
            &engine,
            &goals,
            prior,
            (key, &format!("goal-{key}-waits-on-pin")),
            vec![pin.goal_handle],
        )
        .await;
    }
    goals.created.push(holder);
    goals.created.push(middle);
    goals.created.push(root);
    goals.created.push(pin);
    goals
}

fn evolve_child_under_holder(
    input: &proxiima::spiice::MigrationInput,
    plan: &mut proxiima::spiice::MigrationPlan,
) -> Result<(), proxiima_core::StorageError> {
    first_child_under(input, plan, "holder")
}

/// Every committed state keeps the heads rule
/// (`Proxiima.Goals.prerequisiteRelationAdmitted`). A step that moves the
/// first child under `holder` claims `holder` depended on its own child
/// while `pin` was set: `holder` then waited on `middle` and `middle` on the
/// child, as `pin` pins both edits and each was edited away only after. It
/// is refused whole and the host is told nothing, though every head is
/// admitted; the same child moved under its sibling evolves.
#[tokio::test]
async fn a_cutover_under_which_pinned_waits_reach_a_descendant_is_refused_whole() {
    let goals = waits_pinned_past_a_child("proxiima_goal_pinned_under_holder").await;
    create_head_log(&goals.admin).await;
    let pg = goals
        .pg
        .clone()
        .with_host_state_participant(&HeadHost(Arc::new(HeadLog { refuse: false })));
    let before = stored(&goals).await;
    let refused = cut_over_on(&goals, &pg, to_v2(evolve_child_under_holder))
        .await
        .expect_err("refused");
    assert!(
        matches!(
            &refused,
            proxiima::MigrationError::SchemaEvolution(
                proxiima_core::StorageError::ConstraintViolation(message)
            ) if message.contains(
                "a Goal version comes after every version its relations required before it"
            )
        ),
        "{refused:?}"
    );
    assert_eq!(stored(&goals).await, before, "nothing moved");
    assert!(
        logged_moves(&goals.admin).await.is_empty(),
        "the host is told nothing"
    );

    let control = waits_pinned_past_a_child("proxiima_goal_pinned_under_sibling").await;
    cut_over(&control, to_v2(evolve_child_under_sibling))
        .await
        .expect("a move under the sibling evolves");
}
