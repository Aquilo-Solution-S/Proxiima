//! A host's goal-head port is told every move of a Goal series' current head
//! on the transaction that makes it, and nowhere else
//! (`Proxiima.Goals.headPortCalled`, `Proxiima.Goals.headMoveShape`).
#![allow(clippy::too_many_lines)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use proxiima_core::owner_inverse::{
    EraseAuthorization, OwnerEraseTarget, OwnerExportRecord, OwnerExportTarget, OwnerImportError,
};
use proxiima_core::storage_ports::{
    GoalHeadMove, GoalWritePort, HostStateParticipantId, HostStateReply, HostStateRequest,
    HostStateWritePermit, OwnerInversePort, OwnerWritePermit, StateSurfaceName,
};
use proxiima_core::test_fixtures::authenticated_context;
use proxiima_core::verbs::goal_write::GoalCreateRequest;
use proxiima_core::verbs::goal_write::{
    ChildGoalDraft, ChildGoalDrafts, GoalAtomicContext, GoalAuthorship, GoalPayloadWrite,
    GoalTopologyWrite, GoalTransitionKind, GoalWriteOutcome, IdempotencyKey,
    TransitionGoalAtomicRequest,
};
use proxiima_core::{
    AuthPath, AuthzContext, Engine, GoalAudienceGrantInput, GoalCreatePayloadWriteRequest,
    GoalDecomposeRequest, GoalEditPermit, GoalId, GoalMarkAchievedRequest, GoalModifyRequest,
    GoalPrerequisites, GoalTransitionRequest, OwnerId, OwnerRoles, PauseReason, PendingWork, Role,
    SimpleTextGoalV1, SourceId, SpiiceRegistry, StorageError, SystemAuthority, UserId,
};
use proxiima_pg_testkit::DbGuard;
use proxiima_storage_pg::test_fixtures::{create_user, fresh_pg};
use proxiima_storage_pg::{PgGoalHeadPort, PgHostStateParticipant, PgHostStateSession, PgStorage};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// The host's own log: one row per move, in the order its transactions wrote
/// them. A failing port writes its rows first, so a rollback must take them.
/// `scoped` also writes each move into a host table under ordinary owner row
/// policies; `hold` parks the call until the test drops it.
#[derive(Default)]
struct Log {
    fail: AtomicBool,
    scoped: AtomicBool,
    hold: AtomicBool,
    held: tokio::sync::Notify,
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl PgGoalHeadPort for Log {
    async fn goal_heads_moved(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        moves: &[GoalHeadMove],
    ) -> Result<(), StorageError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        for head in moves {
            sqlx::query(
                "INSERT INTO public.goal_head_log
                    (owner_id, series, prior_t, prior_state, current_t, current_state, cause)
                 VALUES ($1, $2, $3, $4, $5, $6, $7)",
            )
            .bind(head.owner.into_inner())
            .bind(head.series.into_inner())
            .bind(head.prior.map(|v| v.goal.into_inner()))
            .bind(head.prior.map(|v| v.state.list_label()))
            .bind(head.current.map(|v| v.goal.into_inner()))
            .bind(head.current.map(|v| v.state.list_label()))
            .bind(format!("{:?}", head.cause))
            .execute(&mut **tx)
            .await
            .map_err(|error| StorageError::Internal(error.to_string()))?;
            if self.scoped.load(Ordering::SeqCst) {
                sqlx::query(
                    "INSERT INTO goal_host.head_log (owner_id, series, current_t)
                     VALUES ($1, $2, $3)",
                )
                .bind(head.owner.into_inner())
                .bind(head.series.into_inner())
                .bind(head.current.map(|v| v.goal.into_inner()))
                .execute(&mut **tx)
                .await
                .map_err(|error| StorageError::Internal(error.to_string()))?;
            }
        }
        if self.hold.load(Ordering::SeqCst) {
            self.held.notify_one();
            std::future::pending::<()>().await;
        }
        if self.fail.load(Ordering::SeqCst) {
            return Err(StorageError::Internal("the host refused the move".into()));
        }
        Ok(())
    }
}

/// A participant whose only part here is its goal-head port, or none.
struct Host(Option<Arc<Log>>);

#[async_trait::async_trait]
impl PgHostStateParticipant for Host {
    fn participant_id(&self) -> HostStateParticipantId {
        HostStateParticipantId::new("goal-head-log")
    }

    fn declared_tables(&self) -> &'static [StateSurfaceName] {
        &[]
    }

    fn goal_head_port(&self) -> Option<Arc<dyn PgGoalHeadPort>> {
        self.0.clone().map(|log| log as Arc<dyn PgGoalHeadPort>)
    }

    async fn apply(
        &self,
        _: &mut PgHostStateSession<'_, '_>,
        _: &HostStateWritePermit,
        _: HostStateRequest,
    ) -> Result<HostStateReply, StorageError> {
        Err(StorageError::Internal("no host-state command here".into()))
    }
}

/// One logged move: series, prior version and state, current version and
/// state, cause.
type Row = (
    Uuid,
    Option<Uuid>,
    Option<String>,
    Option<Uuid>,
    Option<String>,
    String,
);

struct World {
    pg: PgStorage,
    engine: Engine,
    witness: SystemAuthority,
    owner: OwnerId,
    user: UserId,
    authz: AuthzContext,
    log: Arc<Log>,
    _db: DbGuard,
}

impl World {
    async fn new(prefix: &str) -> TestResult<Self> {
        Self::with_port(prefix, true).await
    }

    async fn with_port(prefix: &str, port: bool) -> TestResult<Self> {
        let (pg, db) = fresh_pg(prefix).await;
        sqlx::query(
            "CREATE TABLE public.goal_head_log (
                seq bigserial PRIMARY KEY,
                owner_id uuid NOT NULL,
                series uuid NOT NULL,
                prior_t uuid,
                prior_state text,
                current_t uuid,
                current_state text,
                cause text NOT NULL)",
        )
        .execute(pg.pool_for_tests())
        .await?;
        sqlx::query("GRANT ALL ON public.goal_head_log, public.goal_head_log_seq_seq TO PUBLIC")
            .execute(pg.pool_for_tests())
            .await?;
        // A host table under the ordinary owner row policies, owned by the
        // host's own role; the serving roles hold only the rights it grants.
        for statement in [
            "CREATE SCHEMA goal_host",
            "CREATE TABLE goal_host.head_log (
                owner_id uuid NOT NULL,
                series uuid NOT NULL,
                current_t uuid)",
            "GRANT USAGE ON SCHEMA goal_host TO PUBLIC",
            "GRANT SELECT, INSERT ON goal_host.head_log TO PUBLIC",
            "SELECT proxiima_core.install_owner_rls_table('goal_host', 'head_log', 'owner_id')",
        ] {
            sqlx::query(statement).execute(pg.pool_for_tests()).await?;
        }
        let log = Arc::new(Log::default());
        let pg = pg.with_host_state_participant(Arc::new(Host(port.then(|| log.clone()))));
        let (engine, witness) = Engine::new_with_system_authority_or_panic_for_tests(
            SpiiceRegistry::new().freeze_or_panic_for_tests(),
            Arc::new(pg.clone()).storage_ports(),
        );
        let user = UserId::new(Uuid::now_v7());
        create_user(pg.pool_for_tests(), user).await?;
        let owner = OwnerId::from(user);
        Ok(Self {
            pg,
            engine,
            witness,
            owner,
            user,
            authz: authenticated_context(AuthzContext::single_owner(&owner, AuthPath::HostBearer)),
            log,
            _db: db,
        })
    }

    async fn rows(&self) -> TestResult<Vec<Row>> {
        Ok(sqlx::query_as(
            "SELECT series, prior_t, prior_state, current_t, current_state, cause
               FROM public.goal_head_log ORDER BY seq",
        )
        .fetch_all(self.pg.pool_for_tests())
        .await?)
    }

    async fn head(&self, series: Uuid) -> TestResult<Option<Uuid>> {
        Ok(
            sqlx::query_scalar("SELECT t FROM proxiima_core.goal_head WHERE handle = $1")
                .bind(series)
                .fetch_optional(self.pg.pool_for_tests())
                .await?,
        )
    }

    fn calls(&self) -> usize {
        self.log.calls.load(Ordering::SeqCst)
    }

    async fn create(&self, key: &str) -> TestResult<GoalWriteOutcome> {
        Ok(self
            .engine
            .create_goal_from_payload_write(
                &self.authz,
                &GoalCreatePayloadWriteRequest {
                    owner: self.owner,
                    topology: topology(),
                    payload: payload(key),
                    request_id: request_id(key),
                    authorship: GoalAuthorship::User,
                    author_self_perspective_id: None,
                },
            )
            .await?)
    }

    async fn transition(
        &self,
        prior: GoalId,
        transition: GoalTransitionKind,
        key: &str,
    ) -> Result<GoalWriteOutcome, proxiima_core::ProtocolError> {
        self.engine
            .transition_goal(
                &self.authz,
                &GoalTransitionRequest {
                    owner: self.owner,
                    prior_goal_id: prior,
                    transition,
                    authorship: GoalAuthorship::User,
                    request_id: request_id(key),
                    author_self_perspective_id: None,
                },
            )
            .await
    }

    /// The same transition straight through the storage port, as a host that
    /// calls storage directly writes it.
    async fn transition_direct(
        &self,
        prior: GoalId,
        transition: GoalTransitionKind,
        key: &str,
    ) -> TestResult<GoalWriteOutcome> {
        let registry = SpiiceRegistry::new().freeze_or_panic_for_tests();
        let permit = OwnerWritePermit::admin_for_tests(self.owner);
        Ok(self
            .pg
            .transition_goal_atomic(
                &TransitionGoalAtomicRequest {
                    owner: self.owner,
                    prior_goal_id: prior,
                    transition,
                    authorship: GoalAuthorship::User,
                    request_id: request_id(key),
                    context: GoalAtomicContext {
                        registry: &registry,
                        author_self_perspective_id: None,
                        publication: None,
                    },
                },
                GoalEditPermit::Owner(&permit),
            )
            .await?)
    }

    /// A person the owner grants `role` on `goal`, and its context.
    async fn guest(&self, goal: proxiima_core::GoalHandle) -> TestResult<(UserId, AuthzContext)> {
        let guest = UserId::new(Uuid::now_v7());
        self.engine
            .grant_goal_access(
                &self.authz,
                &GoalAudienceGrantInput {
                    goal,
                    subject: guest.into(),
                    role: Role::editor(),
                    expires_at: None,
                },
            )
            .await?;
        Ok((
            guest,
            authenticated_context(AuthzContext::for_subject(guest, AuthPath::HostBearer)),
        ))
    }

    async fn transition_as(
        &self,
        authz: &AuthzContext,
        prior: GoalId,
        transition: GoalTransitionKind,
        key: &str,
    ) -> Result<GoalWriteOutcome, proxiima_core::ProtocolError> {
        self.engine
            .transition_goal(
                authz,
                &GoalTransitionRequest {
                    owner: self.owner,
                    prior_goal_id: prior,
                    transition,
                    authorship: GoalAuthorship::User,
                    request_id: request_id(key),
                    author_self_perspective_id: None,
                },
            )
            .await
    }

    async fn scoped_rows(&self) -> TestResult<Vec<(Uuid, Uuid, Option<Uuid>)>> {
        Ok(sqlx::query_as(
            "SELECT owner_id, series, current_t FROM goal_host.head_log ORDER BY current_t",
        )
        .fetch_all(self.pg.pool_for_tests())
        .await?)
    }

    async fn versions(&self, series: Uuid) -> TestResult<i64> {
        Ok(
            sqlx::query_scalar("SELECT count(*)::bigint FROM proxiima_core.goal WHERE handle = $1")
                .bind(series)
                .fetch_one(self.pg.pool_for_tests())
                .await?,
        )
    }

    fn create_request(&self, key: &str) -> GoalCreateRequest<SimpleTextGoalV1> {
        GoalCreateRequest {
            owner: self.owner,
            topology: topology(),
            title: key.to_owned(),
            text: "a goal".to_owned(),
            payload: SimpleTextGoalV1 {},
            request_id: request_id(key),
            authorship: GoalAuthorship::User,
            author_self_perspective_id: None,
        }
    }

    async fn erase(&self) -> TestResult {
        self.pg
            .erase_personal_owner(
                &EraseAuthorization::new_for_tests(OwnerEraseTarget::PersonalOwner {
                    user_id: self.user,
                    drop_event_id: "dropped".to_owned(),
                }),
                self.user,
                self.pg.surfaces(),
            )
            .await?;
        Ok(())
    }
}

fn topology() -> GoalTopologyWrite {
    GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new()).expect("test topology")
}

fn payload(title: &str) -> GoalPayloadWrite {
    GoalPayloadWrite::from_payload(title, "a goal", SimpleTextGoalV1 {}).expect("test payload")
}

fn request_id(key: &str) -> IdempotencyKey {
    IdempotencyKey::new(key).expect("valid idempotency key")
}

fn pause(pending: PendingWork) -> GoalTransitionKind {
    GoalTransitionKind::Pause {
        pending,
        reason: PauseReason::new("waiting").expect("valid reason"),
    }
}

/// Each logged move of `series` names, as prior, the head the one before it
/// left, starting from none (`Causa.HeadMoves.chained_append`).
fn assert_chained(rows: &[Row], series: Uuid) -> Option<Uuid> {
    let mut kept = None;
    for (_, prior, _, current, _, cause) in rows.iter().filter(|row| row.0 == series) {
        assert_eq!(*prior, kept, "{cause} names the head the move before left");
        kept = *current;
    }
    kept
}

#[tokio::test]
async fn every_write_moves_the_head_once_in_its_own_transaction() -> TestResult {
    let w = World::new("goal_heads_writes").await?;
    let created = w.create("lifecycle").await?;
    let series = created.goal_handle.into_inner();
    let started = w
        .transition(created.goal_id, GoalTransitionKind::Start, "start")
        .await?;
    let kept = w
        .transition(started.goal_id, pause(PendingWork::Keep), "pause-keep")
        .await?;
    let resumed = w
        .transition(kept.goal_id, GoalTransitionKind::Resume, "resume")
        .await?;
    let discarded = w
        .transition(
            resumed.goal_id,
            pause(PendingWork::Discard),
            "pause-discard",
        )
        .await?;
    let again = w
        .transition(
            discarded.goal_id,
            GoalTransitionKind::Resume,
            "resume-again",
        )
        .await?;
    let modified = w
        .engine
        .modify_goal(
            &w.authz,
            &GoalModifyRequest {
                prerequisites: None,
                owner: w.owner,
                prior_goal_id: again.goal_id,
                replacement: payload("modified"),
                authorship: GoalAuthorship::User,
                request_id: request_id("modify"),
                evidence: None,
                motivated_by: None,
                author_self_perspective_id: None,
            },
        )
        .await?;
    let children = w
        .engine
        .decompose_goal(
            &w.authz,
            &GoalDecomposeRequest {
                owner: w.owner,
                parent_goal_id: modified.goal_id,
                authorship: GoalAuthorship::User,
                topology: topology(),
                children: ChildGoalDrafts::new(vec![ChildGoalDraft {
                    prerequisites: GoalPrerequisites::default(),
                    payload: payload("child"),
                    evidence: Vec::new(),
                    request_id: request_id("child"),
                }])
                .expect("one child"),
                author_self_perspective_id: None,
            },
        )
        .await?;
    let child = &children.children[0].outcome;
    w.transition(
        child.goal_id,
        GoalTransitionKind::Abandon { note: None },
        "abandon-child",
    )
    .await?;
    let achieved = w
        .engine
        .mark_goal_achieved(
            &w.authz,
            &GoalMarkAchievedRequest {
                note: None,
                owner: w.owner,
                prior_goal_id: modified.goal_id,
                authorship: GoalAuthorship::User,
                request_id: request_id("achieve"),
                evidence: Vec::new(),
                author_self_perspective_id: None,
            },
        )
        .await?;

    let rows = w.rows().await?;
    let causes: Vec<(Uuid, &str, Option<&str>, Option<&str>)> = rows
        .iter()
        .map(|(series, _, prior, _, current, cause)| {
            (
                *series,
                cause.as_str(),
                prior.as_deref(),
                current.as_deref(),
            )
        })
        .collect();
    let child_series = child.goal_handle.into_inner();
    assert_eq!(
        causes,
        vec![
            (series, "Write(Set)", None, Some("Active")),
            (series, "Write(Start)", Some("Active"), Some("InProgress")),
            (
                series,
                "Write(Pause { pending: Keep })",
                Some("InProgress"),
                Some("Paused")
            ),
            (series, "Write(Resume)", Some("Paused"), Some("Active")),
            (
                series,
                "Write(Pause { pending: Discard })",
                Some("Active"),
                Some("Paused")
            ),
            (series, "Write(Resume)", Some("Paused"), Some("Active")),
            (series, "Write(Modify)", Some("Active"), Some("Active")),
            (child_series, "Write(DecomposeChild)", None, Some("Active")),
            (
                child_series,
                "Write(Abandon)",
                Some("Active"),
                Some("Abandoned")
            ),
            (series, "Write(Achieve)", Some("Active"), Some("Achieved")),
        ],
        "one move per committed write, in commit order, with no text"
    );
    assert_eq!(w.calls(), rows.len(), "one call per moving write");
    assert_eq!(
        assert_chained(&rows, series),
        Some(achieved.goal_id.into_inner())
    );
    assert_eq!(assert_chained(&rows, series), w.head(series).await?);
    assert_eq!(
        assert_chained(&rows, child_series),
        w.head(child_series).await?
    );
    Ok(())
}

#[tokio::test]
async fn a_replay_moves_nothing_and_calls_nothing() -> TestResult {
    let w = World::new("goal_heads_replay").await?;
    let created = w.create("replayed").await?;
    let started = w
        .transition(created.goal_id, GoalTransitionKind::Start, "start")
        .await?;
    let (rows, calls) = (w.rows().await?, w.calls());

    let again = w.create("replayed").await?;
    let restarted = w
        .transition(created.goal_id, GoalTransitionKind::Start, "start")
        .await?;
    assert!(again.idempotent_replay && restarted.idempotent_replay);
    assert_eq!(restarted.goal_id, started.goal_id);
    assert_eq!(w.rows().await?, rows, "a replay logs nothing");
    assert_eq!(w.calls(), calls, "a replay never calls the port");

    // A refused write calls nothing either: a Paused Goal cannot start.
    let paused = w
        .transition(started.goal_id, pause(PendingWork::Keep), "pause")
        .await?;
    let calls = w.calls();
    assert!(
        w.transition(paused.goal_id, GoalTransitionKind::Start, "refused")
            .await
            .is_err()
    );
    assert_eq!(w.calls(), calls, "a refused write never calls the port");
    Ok(())
}

#[tokio::test]
async fn a_failing_port_rolls_back_the_move_and_its_own_rows() -> TestResult {
    let w = World::new("goal_heads_rollback").await?;
    let created = w.create("rolled-back").await?;
    let series = created.goal_handle.into_inner();
    let rows = w.rows().await?;

    w.log.fail.store(true, Ordering::SeqCst);
    let refused = w
        .transition(created.goal_id, GoalTransitionKind::Start, "start")
        .await;
    assert!(refused.is_err(), "the host's error refuses the write");
    assert_eq!(w.head(series).await?, Some(created.goal_id.into_inner()));
    assert_eq!(w.rows().await?, rows, "the host's rows roll back with it");
    let versions: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM proxiima_core.goal WHERE handle = $1")
            .bind(series)
            .fetch_one(w.pg.pool_for_tests())
            .await?;
    assert_eq!(versions, 1, "no version was added");

    // The same request runs fresh once the host takes it: nothing of the
    // refused attempt is replayed.
    w.log.fail.store(false, Ordering::SeqCst);
    let started = w
        .transition(created.goal_id, GoalTransitionKind::Start, "start")
        .await?;
    assert!(!started.idempotent_replay);
    let rows = w.rows().await?;
    assert_eq!(
        assert_chained(&rows, series),
        Some(started.goal_id.into_inner())
    );
    Ok(())
}

#[tokio::test]
async fn direct_and_engine_writes_move_heads_alike() -> TestResult {
    let w = World::new("goal_heads_parity").await?;
    let by_engine = w.create("engine").await?;
    let by_storage = w.create("storage").await?;
    w.transition(
        by_engine.goal_id,
        pause(PendingWork::Discard),
        "engine-pause",
    )
    .await?;
    w.transition_direct(
        by_storage.goal_id,
        pause(PendingWork::Discard),
        "storage-pause",
    )
    .await?;
    let rows = w.rows().await?;
    let shape = |series: Uuid| {
        rows.iter()
            .filter(|row| row.0 == series)
            .map(|(_, _, prior, _, current, cause)| (prior.clone(), current.clone(), cause.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        shape(by_engine.goal_handle.into_inner()),
        shape(by_storage.goal_handle.into_inner())
    );
    assert_eq!(shape(by_storage.goal_handle.into_inner()).len(), 2);
    Ok(())
}

#[tokio::test]
async fn rapid_transitions_commit_one_chain() -> TestResult {
    let w = World::new("goal_heads_rapid").await?;
    let created = w.create("rapid").await?;
    let series = created.goal_handle.into_inner();

    // Two writers name the same prior at once: one commits, the other is
    // refused, and only the committed one is logged.
    let (left, right) = tokio::join!(
        w.transition(created.goal_id, pause(PendingWork::Keep), "left"),
        w.transition(created.goal_id, pause(PendingWork::Discard), "right"),
    );
    assert!(
        left.is_ok() != right.is_ok(),
        "exactly one of the two commits"
    );
    let mut head = left.or(right)?.goal_id;

    for round in 0..8 {
        head = w
            .transition(head, GoalTransitionKind::Resume, &format!("resume-{round}"))
            .await?
            .goal_id;
        let pending = if round % 2 == 0 {
            PendingWork::Keep
        } else {
            PendingWork::Discard
        };
        head = w
            .transition(head, pause(pending), &format!("pause-{round}"))
            .await?
            .goal_id;
    }
    let rows = w.rows().await?;
    assert_eq!(rows.len(), 1 + 1 + 16);
    assert_eq!(assert_chained(&rows, series), Some(head.into_inner()));
    assert_eq!(w.head(series).await?, Some(head.into_inner()));
    Ok(())
}

#[tokio::test]
async fn without_a_port_writes_run_as_before() -> TestResult {
    let w = World::with_port("goal_heads_absent", false).await?;
    let created = w.create("absent").await?;
    let started = w
        .transition(created.goal_id, GoalTransitionKind::Start, "start")
        .await?;
    assert_eq!(
        w.head(created.goal_handle.into_inner()).await?,
        Some(started.goal_id.into_inner())
    );
    assert!(w.rows().await?.is_empty());
    assert_eq!(w.calls(), 0);
    Ok(())
}

#[tokio::test]
async fn an_erase_removes_every_head_it_erases() -> TestResult {
    let w = World::new("goal_heads_erase").await?;
    let one = w.create("one").await?;
    let two = w.create("two").await?;
    let two = w
        .transition(two.goal_id, GoalTransitionKind::Start, "start")
        .await?;
    let before = w.rows().await?.len();

    w.erase().await?;
    let rows = w.rows().await?;
    let erased: Vec<_> = rows[before..]
        .iter()
        .map(|(series, prior, _, current, _, cause)| (*series, *prior, *current, cause.as_str()))
        .collect();
    let mut expected = vec![
        (
            one.goal_handle.into_inner(),
            Some(one.goal_id.into_inner()),
            None,
            "Erasure",
        ),
        (
            two.goal_handle.into_inner(),
            Some(two.goal_id.into_inner()),
            None,
            "Erasure",
        ),
    ];
    expected.sort_by_key(|row| row.0);
    assert_eq!(erased, expected, "one removal per erased series, by series");
    assert_eq!(w.head(one.goal_handle.into_inner()).await?, None);
    Ok(())
}

#[tokio::test]
async fn a_failing_port_keeps_the_erase_from_committing() -> TestResult {
    let w = World::new("goal_heads_erase_rollback").await?;
    let created = w.create("kept").await?;
    w.log.fail.store(true, Ordering::SeqCst);
    assert!(w.erase().await.is_err());
    assert_eq!(
        w.head(created.goal_handle.into_inner()).await?,
        Some(created.goal_id.into_inner())
    );
    assert_eq!(w.rows().await?.len(), 1, "only the set is logged");
    Ok(())
}

#[tokio::test]
async fn an_import_starts_each_series_it_brings() -> TestResult {
    let source = World::with_port("goal_heads_import_a", false).await?;
    let first = source.create("first").await?;
    let second = source.create("second").await?;
    let second = source
        .transition(second.goal_id, pause(PendingWork::Discard), "pause")
        .await?;
    let mut stream = Vec::new();
    source
        .pg
        .export_owner(
            &proxiima_core::owner_inverse::ExportAuthorization::new_for_tests(
                OwnerExportTarget::PersonalOwner {
                    user_id: source.user,
                },
            ),
            source.pg.surfaces(),
            &mut stream,
        )
        .await?;

    let receiving = World::new("goal_heads_import_b").await?;
    let operator = AuthzContext::for_system(
        &receiving.witness,
        OwnerRoles::empty_for_subject(UserId::new(Uuid::now_v7())),
    );
    receiving
        .engine
        .import_owner(&operator, &mut stream.as_slice())
        .await?;
    let rows = receiving.rows().await?;
    let imported: Vec<_> = rows
        .iter()
        .map(|(series, prior, _, current, state, cause)| {
            (*series, *prior, *current, state.as_deref(), cause.as_str())
        })
        .collect();
    let mut expected = vec![
        (
            first.goal_handle.into_inner(),
            None,
            Some(first.goal_id.into_inner()),
            Some("Active"),
            "Import",
        ),
        (
            second.goal_handle.into_inner(),
            None,
            Some(second.goal_id.into_inner()),
            Some("Paused"),
            "Import",
        ),
    ];
    expected.sort_by_key(|row| row.0);
    assert_eq!(
        imported, expected,
        "one start per imported series, at its head"
    );
    assert_eq!(receiving.calls(), 1, "one call for the whole import");
    Ok(())
}

/// An import refused whole tells the host nothing: a stream whose start is
/// relabelled a modify, which keeps its state, on an `InProgress` version
/// after an Active one (`Proxiima.Goals.lifecycle`), and one whose set is
/// also relabelled an `InProgress` modify, so its series begins with no
/// birth (`Causa.GoalStep`), each leave no head and call no port; the
/// untouched stream then starts its series once.
#[tokio::test]
async fn a_refused_import_tells_the_host_nothing() -> TestResult {
    let source = World::with_port("goal_heads_import_refused_a", false).await?;
    let created = source.create("relabelled").await?;
    source
        .transition(created.goal_id, GoalTransitionKind::Start, "start")
        .await?;
    let mut stream = Vec::new();
    source
        .pg
        .export_owner(
            &proxiima_core::owner_inverse::ExportAuthorization::new_for_tests(
                OwnerExportTarget::PersonalOwner {
                    user_id: source.user,
                },
            ),
            source.pg.surfaces(),
            &mut stream,
        )
        .await?;
    // The stream with each change in `relabels` recorded as an `InProgress`
    // modify.
    let relabelled = |relabels: &[&str]| -> Vec<u8> {
        stream
            .split_inclusive(|byte| *byte == b'\n')
            .flat_map(|line| {
                let record = match serde_json::from_slice(line).expect("a record") {
                    OwnerExportRecord::Row { table, mut row }
                        if table == "proxiima_core.goal"
                            && relabels.iter().any(|kind| row["change_kind"] == *kind) =>
                    {
                        row["change_kind"] = serde_json::json!("modify");
                        row["state"] = serde_json::json!("InProgress");
                        OwnerExportRecord::Row { table, row }
                    }
                    other => other,
                };
                record.to_jsonl_line().expect("a record encodes")
            })
            .collect()
    };

    let receiving = World::new("goal_heads_import_refused_b").await?;
    let operator = AuthzContext::for_system(
        &receiving.witness,
        OwnerRoles::empty_for_subject(UserId::new(Uuid::now_v7())),
    );
    for relabels in [&["start"][..], &["set", "start"]] {
        let refused = receiving
            .engine
            .import_owner(&operator, &mut relabelled(relabels).as_slice())
            .await;
        assert!(
            matches!(refused, Err(OwnerImportError::Refused(_))),
            "{relabels:?}: {refused:?}"
        );
        assert_eq!(receiving.calls(), 0, "{relabels:?}: no port call");
        assert!(
            receiving.rows().await?.is_empty(),
            "{relabels:?}: no host row"
        );
        assert_eq!(
            receiving.head(created.goal_handle.into_inner()).await?,
            None,
            "{relabels:?}"
        );
    }
    receiving
        .engine
        .import_owner(&operator, &mut stream.as_slice())
        .await?;
    assert_eq!(receiving.calls(), 1, "the untouched stream is told once");
    Ok(())
}

/// An import whose history no order of writes admits tells the host
/// nothing, though each head names an Achieved series: `second` following up
/// `first`, whose edit and achieve wait on `second`, so `second` existed
/// before `first` was Achieved and was set after it
/// (`Proxiima.Goals.followDeclarable`, `Proxiima.Goals.prerequisiteDeclarable`);
/// and the two following each other up on every version. Each leaves no
/// head and calls no port; the untouched stream then starts each series
/// once.
#[tokio::test]
async fn an_import_no_order_of_writes_leaves_tells_the_host_nothing() -> TestResult {
    let source = World::with_port("goal_heads_follow_order_a", false).await?;
    let first = source.create("order-first").await?;
    let second = source.create("order-second").await?;
    let edited = source
        .engine
        .modify_goal(
            &source.authz,
            &GoalModifyRequest {
                prerequisites: Some(GoalPrerequisites::new(vec![second.goal_handle])?),
                owner: source.owner,
                prior_goal_id: first.goal_id,
                replacement: payload("order-first"),
                authorship: GoalAuthorship::User,
                request_id: request_id("order-first-edit"),
                evidence: None,
                motivated_by: None,
                author_self_perspective_id: None,
            },
        )
        .await?;
    for (prior, key) in [(edited.goal_id, "first"), (second.goal_id, "second")] {
        source
            .engine
            .mark_goal_achieved(
                &source.authz,
                &GoalMarkAchievedRequest {
                    note: None,
                    owner: source.owner,
                    prior_goal_id: prior,
                    authorship: GoalAuthorship::User,
                    request_id: request_id(&format!("order-{key}-done")),
                    evidence: Vec::new(),
                    author_self_perspective_id: None,
                },
            )
            .await?;
    }
    let series = [
        first.goal_handle.into_inner(),
        second.goal_handle.into_inner(),
    ];
    let mut stream = Vec::new();
    source
        .pg
        .export_owner(
            &proxiima_core::owner_inverse::ExportAuthorization::new_for_tests(
                OwnerExportTarget::PersonalOwner {
                    user_id: source.user,
                },
            ),
            source.pg.surfaces(),
            &mut stream,
        )
        .await?;
    // The stream with each series in `follows` following up the other.
    let following = |follows: &[Uuid]| -> Vec<u8> {
        stream
            .split_inclusive(|byte| *byte == b'\n')
            .flat_map(|line| {
                let record = match serde_json::from_slice(line).expect("a record") {
                    OwnerExportRecord::Row { table, mut row }
                        if table == "proxiima_core.goal"
                            && follows
                                .iter()
                                .any(|h| row["handle"] == serde_json::json!(h)) =>
                    {
                        let other = if row["handle"] == serde_json::json!(series[0]) {
                            series[1]
                        } else {
                            series[0]
                        };
                        row["follows_handle"] = serde_json::json!(other);
                        OwnerExportRecord::Row { table, row }
                    }
                    other => other,
                };
                record.to_jsonl_line().expect("a record encodes")
            })
            .collect()
    };

    let receiving = World::new("goal_heads_follow_order_b").await?;
    let operator = AuthzContext::for_system(
        &receiving.witness,
        OwnerRoles::empty_for_subject(UserId::new(Uuid::now_v7())),
    );
    for follows in [&series[1..], &series[..]] {
        let refused = receiving
            .engine
            .import_owner(&operator, &mut following(follows).as_slice())
            .await;
        assert!(
            matches!(refused, Err(OwnerImportError::Refused(_))),
            "{follows:?}: {refused:?}"
        );
        assert_eq!(receiving.calls(), 0, "{follows:?}: no port call");
        assert!(
            receiving.rows().await?.is_empty(),
            "{follows:?}: no host row"
        );
        for handle in &series {
            assert_eq!(receiving.head(*handle).await?, None, "{follows:?}");
        }
    }
    receiving
        .engine
        .import_owner(&operator, &mut stream.as_slice())
        .await?;
    assert_eq!(receiving.calls(), 1, "the untouched stream is told once");
    Ok(())
}

/// An import that leaves two children of one decomposition born waiting on
/// each other tells the host nothing, though their edits since cleared both
/// lists: a decomposition admits its children's declarations before it
/// writes any child (`Proxiima.Goals.prerequisiteDeclarable`). It leaves no
/// head and calls no port; the untouched stream then starts each series
/// once.
#[tokio::test]
async fn an_import_of_siblings_born_waiting_on_each_other_tells_the_host_nothing() -> TestResult {
    let source = World::with_port("goal_heads_siblings_a", false).await?;
    let root = source.create("siblings-root").await?;
    let names = ["siblings-first", "siblings-second"];
    let children = source
        .engine
        .decompose_goal(
            &source.authz,
            &GoalDecomposeRequest {
                owner: source.owner,
                parent_goal_id: root.goal_id,
                authorship: GoalAuthorship::User,
                topology: topology(),
                children: ChildGoalDrafts::new(
                    names
                        .into_iter()
                        .map(|name| ChildGoalDraft {
                            prerequisites: GoalPrerequisites::default(),
                            payload: payload(name),
                            evidence: Vec::new(),
                            request_id: request_id(name),
                        })
                        .collect(),
                )
                .expect("two children"),
                author_self_perspective_id: None,
            },
        )
        .await?
        .children;
    for (child, name) in children.iter().zip(names) {
        source
            .engine
            .modify_goal(
                &source.authz,
                &GoalModifyRequest {
                    prerequisites: None,
                    owner: source.owner,
                    prior_goal_id: child.outcome.goal_id,
                    replacement: payload(name),
                    authorship: GoalAuthorship::User,
                    request_id: request_id(&format!("{name}-edit")),
                    evidence: None,
                    motivated_by: None,
                    author_self_perspective_id: None,
                },
            )
            .await?;
    }
    let series = [
        root.goal_handle.into_inner(),
        children[0].outcome.goal_handle.into_inner(),
        children[1].outcome.goal_handle.into_inner(),
    ];
    let mut stream = Vec::new();
    source
        .pg
        .export_owner(
            &proxiima_core::owner_inverse::ExportAuthorization::new_for_tests(
                OwnerExportTarget::PersonalOwner {
                    user_id: source.user,
                },
            ),
            source.pg.surfaces(),
            &mut stream,
        )
        .await?;
    let born_waiting: Vec<u8> = stream
        .split_inclusive(|byte| *byte == b'\n')
        .flat_map(|line| {
            let record = match serde_json::from_slice(line).expect("a record") {
                OwnerExportRecord::Row { table, mut row }
                    if table == "proxiima_core.goal" && row["change_kind"] == "decompose_child" =>
                {
                    let other = if row["handle"] == serde_json::json!(series[1]) {
                        series[2]
                    } else {
                        series[1]
                    };
                    row["prerequisite_handles"] = serde_json::json!([other]);
                    OwnerExportRecord::Row { table, row }
                }
                other => other,
            };
            record.to_jsonl_line().expect("a record encodes")
        })
        .collect();

    let receiving = World::new("goal_heads_siblings_b").await?;
    let operator = AuthzContext::for_system(
        &receiving.witness,
        OwnerRoles::empty_for_subject(UserId::new(Uuid::now_v7())),
    );
    let refused = receiving
        .engine
        .import_owner(&operator, &mut born_waiting.as_slice())
        .await;
    assert!(
        matches!(refused, Err(OwnerImportError::Refused(_))),
        "{refused:?}"
    );
    assert_eq!(receiving.calls(), 0, "no port call");
    assert!(receiving.rows().await?.is_empty(), "no host row");
    for handle in &series {
        assert_eq!(receiving.head(*handle).await?, None);
    }
    receiving
        .engine
        .import_owner(&operator, &mut stream.as_slice())
        .await?;
    assert_eq!(receiving.calls(), 1, "the untouched stream is told once");
    Ok(())
}

/// An import whose set follows up `closer` and was born waiting on
/// `closer`'s child `dropped`, abandoned before `closer` was achieved, tells
/// the host nothing: a set admits both at one read
/// (`Proxiima.Goals.followDeclarable`, `Proxiima.Goals.prerequisiteDeclarable`),
/// and no instant had `closer` Achieved and `dropped` not Abandoned. It
/// leaves no head and calls no port; the untouched stream is then told once.
#[tokio::test]
async fn an_import_of_a_set_waiting_on_a_goal_closed_before_its_follow_up_tells_the_host_nothing()
-> TestResult {
    let source = World::with_port("goal_heads_closed_wait_a", false).await?;
    let closer = source.create("closed-wait-closer").await?;
    let dropped = source
        .engine
        .decompose_goal(
            &source.authz,
            &GoalDecomposeRequest {
                owner: source.owner,
                parent_goal_id: closer.goal_id,
                authorship: GoalAuthorship::User,
                topology: topology(),
                children: ChildGoalDrafts::new(vec![ChildGoalDraft {
                    prerequisites: GoalPrerequisites::default(),
                    payload: payload("closed-wait-dropped"),
                    evidence: Vec::new(),
                    request_id: request_id("closed-wait-dropped"),
                }])
                .expect("one child"),
                author_self_perspective_id: None,
            },
        )
        .await?
        .children
        .remove(0)
        .outcome;
    source
        .transition(
            dropped.goal_id,
            GoalTransitionKind::Abandon { note: None },
            "closed-wait-abandon",
        )
        .await?;
    source
        .engine
        .mark_goal_achieved(
            &source.authz,
            &GoalMarkAchievedRequest {
                note: None,
                owner: source.owner,
                prior_goal_id: closer.goal_id,
                authorship: GoalAuthorship::User,
                request_id: request_id("closed-wait-achieve"),
                evidence: Vec::new(),
                author_self_perspective_id: None,
            },
        )
        .await?;
    let follower = source
        .engine
        .create_goal_from_payload_write(
            &source.authz,
            &GoalCreatePayloadWriteRequest {
                owner: source.owner,
                topology: topology().with_follows(Some(closer.goal_handle)),
                payload: payload("closed-wait-follower"),
                request_id: request_id("closed-wait-follower"),
                authorship: GoalAuthorship::User,
                author_self_perspective_id: None,
            },
        )
        .await?;
    let series = [
        closer.goal_handle.into_inner(),
        dropped.goal_handle.into_inner(),
        follower.goal_handle.into_inner(),
    ];
    let mut stream = Vec::new();
    source
        .pg
        .export_owner(
            &proxiima_core::owner_inverse::ExportAuthorization::new_for_tests(
                OwnerExportTarget::PersonalOwner {
                    user_id: source.user,
                },
            ),
            source.pg.surfaces(),
            &mut stream,
        )
        .await?;
    let born_waiting: Vec<u8> = stream
        .split_inclusive(|byte| *byte == b'\n')
        .flat_map(|line| {
            let record = match serde_json::from_slice(line).expect("a record") {
                OwnerExportRecord::Row { table, mut row }
                    if table == "proxiima_core.goal"
                        && row["handle"] == serde_json::json!(series[2]) =>
                {
                    row["prerequisite_handles"] = serde_json::json!([series[1]]);
                    OwnerExportRecord::Row { table, row }
                }
                other => other,
            };
            record.to_jsonl_line().expect("a record encodes")
        })
        .collect();

    let receiving = World::new("goal_heads_closed_wait_b").await?;
    let operator = AuthzContext::for_system(
        &receiving.witness,
        OwnerRoles::empty_for_subject(UserId::new(Uuid::now_v7())),
    );
    let refused = receiving
        .engine
        .import_owner(&operator, &mut born_waiting.as_slice())
        .await;
    assert!(
        matches!(refused, Err(OwnerImportError::Refused(_))),
        "{refused:?}"
    );
    assert_eq!(receiving.calls(), 0, "no port call");
    assert!(receiving.rows().await?.is_empty(), "no host row");
    for handle in &series {
        assert_eq!(receiving.head(*handle).await?, None);
    }
    receiving
        .engine
        .import_owner(&operator, &mut stream.as_slice())
        .await?;
    assert_eq!(receiving.calls(), 1, "the untouched stream is told once");
    Ok(())
}

/// An import whose edits of `a` and `b` wait on each other while `c`,
/// pinning both, is set tells the host nothing: every committed state keeps
/// the heads rule (`Proxiima.Goals.prerequisiteRelationAdmitted`), and both
/// waits stood there until `a` and `b` were edited to wait on `c`. It leaves
/// no head and calls no port; the untouched stream is then told once.
#[tokio::test]
async fn an_import_of_waits_that_stood_together_in_a_cycle_tells_the_host_nothing() -> TestResult {
    let source = World::with_port("goal_heads_pinned_a", false).await?;
    let edit = |prior: GoalId, key: &str, waits_on: Option<Vec<proxiima_core::GoalHandle>>| {
        let request = GoalModifyRequest {
            prerequisites: waits_on
                .map(|handles| GoalPrerequisites::new(handles).expect("distinct")),
            owner: source.owner,
            prior_goal_id: prior,
            replacement: payload(key),
            authorship: GoalAuthorship::User,
            request_id: request_id(key),
            evidence: None,
            motivated_by: None,
            author_self_perspective_id: None,
        };
        let world = &source;
        async move { world.engine.modify_goal(&world.authz, &request).await }
    };
    let a = source.create("pinned-a").await?;
    let b = source.create("pinned-b").await?;
    let a1 = edit(a.goal_id, "pinned-a1", None).await?;
    let b1 = edit(b.goal_id, "pinned-b1", None).await?;
    let pins = [a1.goal_id, b1.goal_id]
        .into_iter()
        .map(proxiima_core::verbs::goal_write::GoalDependencyRef::new)
        .collect();
    let c = source
        .engine
        .create_goal_from_payload_write(
            &source.authz,
            &GoalCreatePayloadWriteRequest {
                owner: source.owner,
                topology: GoalTopologyWrite::new(Vec::new(), pins, Vec::new())
                    .expect("distinct pins"),
                payload: payload("pinned-c"),
                request_id: request_id("pinned-c"),
                authorship: GoalAuthorship::User,
                author_self_perspective_id: None,
            },
        )
        .await?;
    edit(a1.goal_id, "pinned-a2", Some(vec![c.goal_handle])).await?;
    edit(b1.goal_id, "pinned-b2", Some(vec![c.goal_handle])).await?;
    let series = [
        a.goal_handle.into_inner(),
        b.goal_handle.into_inner(),
        c.goal_handle.into_inner(),
    ];
    let mut stream = Vec::new();
    source
        .pg
        .export_owner(
            &proxiima_core::owner_inverse::ExportAuthorization::new_for_tests(
                OwnerExportTarget::PersonalOwner {
                    user_id: source.user,
                },
            ),
            source.pg.surfaces(),
            &mut stream,
        )
        .await?;
    // Each edit before `c` waits on the other's series.
    let waits = [
        (a1.goal_id.into_inner(), series[1]),
        (b1.goal_id.into_inner(), series[0]),
    ];
    let planted: Vec<u8> = stream
        .split_inclusive(|byte| *byte == b'\n')
        .flat_map(|line| {
            let record = match serde_json::from_slice(line).expect("a record") {
                OwnerExportRecord::Row { table, mut row } if table == "proxiima_core.goal" => {
                    if let Some((_, other)) =
                        waits.iter().find(|(t, _)| row["t"] == serde_json::json!(t))
                    {
                        row["prerequisite_handles"] = serde_json::json!([other]);
                    }
                    OwnerExportRecord::Row { table, row }
                }
                other => other,
            };
            record.to_jsonl_line().expect("a record encodes")
        })
        .collect();

    let receiving = World::new("goal_heads_pinned_b").await?;
    let operator = AuthzContext::for_system(
        &receiving.witness,
        OwnerRoles::empty_for_subject(UserId::new(Uuid::now_v7())),
    );
    let refused = receiving
        .engine
        .import_owner(&operator, &mut planted.as_slice())
        .await;
    assert!(
        matches!(refused, Err(OwnerImportError::Refused(_))),
        "{refused:?}"
    );
    assert_eq!(receiving.calls(), 0, "no port call");
    assert!(receiving.rows().await?.is_empty(), "no host row");
    for handle in &series {
        assert_eq!(receiving.head(*handle).await?, None);
    }
    receiving
        .engine
        .import_owner(&operator, &mut stream.as_slice())
        .await?;
    assert_eq!(receiving.calls(), 1, "the untouched stream is told once");
    Ok(())
}

/// An import whose edits of `a` and `b` wait on each other, each before the
/// other's replacement, tells the host nothing: `c` pins `a`'s edit and
/// `b`'s replacement waits on `c`, `d` the other way, so neither wait could
/// have ended first (`Proxiima.Goals.carriedHistory`), though no version
/// stood inside both. It leaves no head and calls no port; the untouched
/// stream is then told once.
#[tokio::test]
async fn an_import_of_waits_crossed_past_each_others_ends_tells_the_host_nothing() -> TestResult {
    let source = World::with_port("goal_heads_crossed_a", false).await?;
    let world = &source;
    let edit = |prior: GoalId, key: &str, waits_on: Option<Vec<proxiima_core::GoalHandle>>| {
        let request = GoalModifyRequest {
            prerequisites: waits_on
                .map(|handles| GoalPrerequisites::new(handles).expect("distinct")),
            owner: world.owner,
            prior_goal_id: prior,
            replacement: payload(key),
            authorship: GoalAuthorship::User,
            request_id: request_id(key),
            evidence: None,
            motivated_by: None,
            author_self_perspective_id: None,
        };
        async move { world.engine.modify_goal(&world.authz, &request).await }
    };
    let pinning = |key: &str, pinned: GoalId| {
        let request = GoalCreatePayloadWriteRequest {
            owner: world.owner,
            topology: GoalTopologyWrite::new(
                Vec::new(),
                vec![proxiima_core::verbs::goal_write::GoalDependencyRef::new(
                    pinned,
                )],
                Vec::new(),
            )
            .expect("one pin"),
            payload: payload(key),
            request_id: request_id(key),
            authorship: GoalAuthorship::User,
            author_self_perspective_id: None,
        };
        async move {
            world
                .engine
                .create_goal_from_payload_write(&world.authz, &request)
                .await
        }
    };
    let a = source.create("crossed-a").await?;
    let b = source.create("crossed-b").await?;
    let a1 = edit(a.goal_id, "crossed-a1", None).await?;
    let b1 = edit(b.goal_id, "crossed-b1", None).await?;
    let c = pinning("crossed-c", a1.goal_id).await?;
    let d = pinning("crossed-d", b1.goal_id).await?;
    edit(a1.goal_id, "crossed-a2", Some(vec![d.goal_handle])).await?;
    edit(b1.goal_id, "crossed-b2", Some(vec![c.goal_handle])).await?;
    let series = [a, b, c, d].map(|goal| goal.goal_handle.into_inner());
    let mut stream = Vec::new();
    source
        .pg
        .export_owner(
            &proxiima_core::owner_inverse::ExportAuthorization::new_for_tests(
                OwnerExportTarget::PersonalOwner {
                    user_id: source.user,
                },
            ),
            source.pg.surfaces(),
            &mut stream,
        )
        .await?;
    // Each edit waits on the other's series.
    let waits = [
        (a1.goal_id.into_inner(), series[1]),
        (b1.goal_id.into_inner(), series[0]),
    ];
    let planted: Vec<u8> = stream
        .split_inclusive(|byte| *byte == b'\n')
        .flat_map(|line| {
            let record = match serde_json::from_slice(line).expect("a record") {
                OwnerExportRecord::Row { table, mut row } if table == "proxiima_core.goal" => {
                    if let Some((_, other)) =
                        waits.iter().find(|(t, _)| row["t"] == serde_json::json!(t))
                    {
                        row["prerequisite_handles"] = serde_json::json!([other]);
                    }
                    OwnerExportRecord::Row { table, row }
                }
                other => other,
            };
            record.to_jsonl_line().expect("a record encodes")
        })
        .collect();

    let receiving = World::new("goal_heads_crossed_b").await?;
    let operator = AuthzContext::for_system(
        &receiving.witness,
        OwnerRoles::empty_for_subject(UserId::new(Uuid::now_v7())),
    );
    let refused = receiving
        .engine
        .import_owner(&operator, &mut planted.as_slice())
        .await;
    assert!(
        matches!(refused, Err(OwnerImportError::Refused(_))),
        "{refused:?}"
    );
    assert_eq!(receiving.calls(), 0, "no port call");
    assert!(receiving.rows().await?.is_empty(), "no host row");
    for handle in &series {
        assert_eq!(receiving.head(*handle).await?, None);
    }
    receiving
        .engine
        .import_owner(&operator, &mut stream.as_slice())
        .await?;
    assert_eq!(receiving.calls(), 1, "the untouched stream is told once");
    Ok(())
}

/// An import that leaves an open child under a closed parent whose versions
/// record no change tells the host nothing (`Causa.GoalForestInv.noOpenUnderClosed`):
/// `kid`, open, moved on every version under the unrecorded Achieved `done`
/// or Abandoned `dropped`, leaves no head and calls no port. The same
/// unrecorded parents with `kid` left under the open `root` import, and the
/// host is told once.
#[tokio::test]
async fn an_import_of_an_open_child_under_an_unrecorded_close_tells_the_host_nothing() -> TestResult
{
    let source = World::with_port("goal_heads_unrecorded_close_a", false).await?;
    let done = source.create("unrecorded-done").await?;
    source
        .engine
        .mark_goal_achieved(
            &source.authz,
            &GoalMarkAchievedRequest {
                owner: source.owner,
                prior_goal_id: done.goal_id,
                authorship: GoalAuthorship::User,
                request_id: request_id("unrecorded-done-achieve"),
                evidence: Vec::new(),
                note: None,
                author_self_perspective_id: None,
            },
        )
        .await?;
    let dropped = source.create("unrecorded-dropped").await?;
    source
        .transition(
            dropped.goal_id,
            GoalTransitionKind::Abandon { note: None },
            "unrecorded-dropped-abandon",
        )
        .await?;
    let root = source.create("unrecorded-root").await?;
    let kid = source
        .engine
        .decompose_goal(
            &source.authz,
            &GoalDecomposeRequest {
                owner: source.owner,
                parent_goal_id: root.goal_id,
                authorship: GoalAuthorship::User,
                topology: topology(),
                children: ChildGoalDrafts::new(vec![ChildGoalDraft {
                    prerequisites: GoalPrerequisites::default(),
                    payload: payload("unrecorded-kid"),
                    evidence: Vec::new(),
                    request_id: request_id("unrecorded-kid"),
                }])
                .expect("one child"),
                author_self_perspective_id: None,
            },
        )
        .await?
        .children
        .remove(0)
        .outcome;
    let series = [done, dropped, root, kid].map(|goal| goal.goal_handle.into_inner());
    let mut stream = Vec::new();
    source
        .pg
        .export_owner(
            &proxiima_core::owner_inverse::ExportAuthorization::new_for_tests(
                OwnerExportTarget::PersonalOwner {
                    user_id: source.user,
                },
            ),
            source.pg.surfaces(),
            &mut stream,
        )
        .await?;
    // The stream with `done` and `dropped` recording no change, and `kid`
    // under `parent` when given.
    let planted = |parent: Option<Uuid>| -> Vec<u8> {
        stream
            .split_inclusive(|byte| *byte == b'\n')
            .flat_map(|line| {
                let record = match serde_json::from_slice(line).expect("a record") {
                    OwnerExportRecord::Row { table, mut row } if table == "proxiima_core.goal" => {
                        if series[..2]
                            .iter()
                            .any(|h| row["handle"] == serde_json::json!(h))
                        {
                            for column in [
                                "change_kind",
                                "change_note",
                                "change_pending",
                                "change_reason",
                            ] {
                                row[column] = serde_json::Value::Null;
                            }
                        }
                        if let Some(parent) =
                            parent.filter(|_| row["handle"] == serde_json::json!(series[3]))
                        {
                            row["parent_handle"] = serde_json::json!(parent);
                        }
                        OwnerExportRecord::Row { table, row }
                    }
                    other => other,
                };
                record.to_jsonl_line().expect("a record encodes")
            })
            .collect()
    };

    let receiving = World::new("goal_heads_unrecorded_close_b").await?;
    let operator = AuthzContext::for_system(
        &receiving.witness,
        OwnerRoles::empty_for_subject(UserId::new(Uuid::now_v7())),
    );
    for (parent, what) in [(series[0], "achieved"), (series[1], "abandoned")] {
        let refused = receiving
            .engine
            .import_owner(&operator, &mut planted(Some(parent)).as_slice())
            .await;
        assert!(
            matches!(
                &refused,
                Err(OwnerImportError::Refused(
                    proxiima_core::owner_inverse::OwnerImportRefusal::BrokenRule { rule, .. }
                )) if rule == "an open Goal stands under an Achieved or Abandoned parent"
            ),
            "{what}: {refused:?}"
        );
        assert_eq!(receiving.calls(), 0, "{what}: no port call");
        assert!(receiving.rows().await?.is_empty(), "{what}: no host row");
        for handle in &series {
            assert_eq!(receiving.head(*handle).await?, None, "{what}");
        }
    }
    receiving
        .engine
        .import_owner(&operator, &mut planted(None).as_slice())
        .await?;
    assert_eq!(
        receiving.calls(),
        1,
        "the unrecorded closes alone are told once"
    );
    Ok(())
}

#[tokio::test]
async fn a_guest_edit_is_told_once_its_grant_still_holds() -> TestResult {
    let w = World::new("goal_heads_guest").await?;
    let created = w.create("guest").await?;
    let (_, guest) = w.guest(created.goal_handle).await?;
    let calls = w.calls();
    let paused = w
        .transition_as(
            &guest,
            created.goal_id,
            pause(PendingWork::Keep),
            "guest-pause",
        )
        .await?;
    assert_eq!(w.calls(), calls + 1);
    let rows = w.rows().await?;
    assert_eq!(
        assert_chained(&rows, created.goal_handle.into_inner()),
        Some(paused.goal_id.into_inner())
    );
    Ok(())
}

/// The guest's grant lapses inside the edit, after its first check: the
/// edit's final authority check refuses it, nothing commits, and the host
/// is never told of the refused move.
#[tokio::test]
async fn a_grant_that_lapses_mid_edit_refuses_it_before_the_host_hears() -> TestResult {
    let w = World::new("goal_heads_lapsed").await?;
    let created = w.create("lapsed").await?;
    let series = created.goal_handle.into_inner();
    let (guest, authz) = w.guest(created.goal_handle).await?;
    // Owned by the test's own role, which no row policy limits: once the
    // edit writes its version, the guest's grant is over.
    for statement in [
        "CREATE FUNCTION public.lapse_guest_grant() RETURNS trigger
            LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog AS $$
         BEGIN
             UPDATE proxiima_core.goal_access_grant
                SET expires_at = statement_timestamp() - interval '1 second'
              WHERE goal_handle = NEW.handle
                AND subject_id = (SELECT subject FROM public.lapsing_guest);
             RETURN NEW;
         END $$",
        "CREATE TABLE public.lapsing_guest (subject uuid NOT NULL)",
        "CREATE TRIGGER lapse_guest_grant AFTER INSERT ON proxiima_core.goal
            FOR EACH ROW EXECUTE FUNCTION public.lapse_guest_grant()",
    ] {
        sqlx::query(statement)
            .execute(w.pg.pool_for_tests())
            .await?;
    }
    sqlx::query("INSERT INTO public.lapsing_guest VALUES ($1)")
        .bind(guest.into_inner())
        .execute(w.pg.pool_for_tests())
        .await?;
    let (rows, calls) = (w.rows().await?, w.calls());

    let refused = w
        .transition_as(
            &authz,
            created.goal_id,
            pause(PendingWork::Keep),
            "lapsed-pause",
        )
        .await;
    assert!(refused.is_err(), "the final check refuses: {refused:?}");
    assert_eq!(w.calls(), calls, "the host never hears of a refused move");
    assert_eq!(w.rows().await?, rows);
    assert_eq!(w.head(series).await?, Some(created.goal_id.into_inner()));
    assert_eq!(w.versions(series).await?, 1);
    let grant_kept: bool = sqlx::query_scalar(
        "SELECT expires_at IS NULL FROM proxiima_core.goal_access_grant
          WHERE goal_handle = $1 AND subject_id = $2",
    )
    .bind(series)
    .bind(guest.into_inner())
    .fetch_one(w.pg.pool_for_tests())
    .await?;
    assert!(grant_kept, "the lapse rolled back with the edit");
    Ok(())
}

/// The port writes on the step's own transaction, role and scope: a host
/// table under ordinary owner row policies takes the owner's own moves.
#[tokio::test]
async fn a_host_table_under_row_policies_takes_the_owners_moves() -> TestResult {
    let w = World::new("goal_heads_scoped").await?;
    w.log.scoped.store(true, Ordering::SeqCst);
    let created = w.create("scoped").await?;
    let started = w
        .transition(created.goal_id, GoalTransitionKind::Start, "start")
        .await?;
    let series = created.goal_handle.into_inner();
    let owner = w.owner.into_inner();
    assert_eq!(
        w.scoped_rows().await?,
        vec![
            (owner, series, Some(created.goal_id.into_inner())),
            (owner, series, Some(started.goal_id.into_inner())),
        ]
    );
    Ok(())
}

/// A guest's edit runs on the guest's Goal route, whose scope writes no row
/// of the owner's in an ordinary owner table: the host's insert is refused
/// there, and the refusal takes the edit with it.
#[tokio::test]
async fn a_guest_edit_gets_no_owner_row_rights_for_the_host() -> TestResult {
    let w = World::new("goal_heads_scoped_guest").await?;
    let created = w.create("scoped-guest").await?;
    let (_, guest) = w.guest(created.goal_handle).await?;
    w.log.scoped.store(true, Ordering::SeqCst);
    let series = created.goal_handle.into_inner();
    let calls = w.calls();
    let refused = w
        .transition_as(
            &guest,
            created.goal_id,
            pause(PendingWork::Keep),
            "guest-pause",
        )
        .await;
    // The same edit commits without the scoped insert
    // (`a_guest_edit_is_told_once_its_grant_still_holds`).
    assert!(
        refused.is_err(),
        "the owner rows stay out of the guest's reach"
    );
    assert_eq!(w.calls(), calls + 1, "refused inside the host's call");
    assert!(w.scoped_rows().await?.is_empty());
    assert_eq!(w.head(series).await?, Some(created.goal_id.into_inner()));
    assert_eq!(w.versions(series).await?, 1);
    Ok(())
}

#[tokio::test]
async fn a_unit_tells_the_host_its_creates_when_it_commits() -> TestResult {
    let w = World::new("goal_heads_unit").await?;
    let mut unit = w.engine.unit_of_work(&w.authz).await?;
    let one = unit.create_goal(w.create_request("unit-one")).await?;
    let two = unit.create_goal(w.create_request("unit-two")).await?;
    assert_eq!(w.calls(), 0, "nothing is told before the commit");
    unit.commit().await?;
    assert_eq!(w.calls(), 1, "one call for the unit");
    let mut logged: Vec<_> = w
        .rows()
        .await?
        .into_iter()
        .map(|(series, prior, _, current, state, cause)| (series, prior, current, state, cause))
        .collect();
    logged.sort_by_key(|row| row.0);
    let mut expected = vec![
        (
            one.goal_handle.into_inner(),
            None,
            Some(one.goal_id.into_inner()),
            Some("Active".to_owned()),
            "Write(Set)".to_owned(),
        ),
        (
            two.goal_handle.into_inner(),
            None,
            Some(two.goal_id.into_inner()),
            Some("Active".to_owned()),
            "Write(Set)".to_owned(),
        ),
    ];
    expected.sort_by_key(|row| row.0);
    assert_eq!(logged, expected);
    Ok(())
}

#[tokio::test]
async fn a_unit_dropped_before_commit_tells_and_keeps_nothing() -> TestResult {
    let w = World::new("goal_heads_unit_drop").await?;
    let mut unit = w.engine.unit_of_work(&w.authz).await?;
    let created = unit.create_goal(w.create_request("dropped")).await?;
    drop(unit);
    assert_eq!(w.calls(), 0);
    assert!(w.rows().await?.is_empty());
    assert_eq!(w.head(created.goal_handle.into_inner()).await?, None);
    Ok(())
}

#[tokio::test]
async fn a_failing_port_refuses_the_units_commit() -> TestResult {
    let w = World::new("goal_heads_unit_fail").await?;
    w.log.fail.store(true, Ordering::SeqCst);
    let mut unit = w.engine.unit_of_work(&w.authz).await?;
    let created = unit.create_goal(w.create_request("refused")).await?;
    assert!(unit.commit().await.is_err());
    assert_eq!(w.calls(), 1);
    assert!(w.rows().await?.is_empty(), "the host's rows roll back too");
    assert_eq!(w.head(created.goal_handle.into_inner()).await?, None);
    Ok(())
}

/// A commit cancelled while the host holds its call leaves nothing: the
/// transaction goes with the dropped future.
#[tokio::test]
async fn a_commit_cancelled_inside_the_port_keeps_nothing() -> TestResult {
    let w = World::new("goal_heads_unit_cancel").await?;
    w.log.hold.store(true, Ordering::SeqCst);
    let mut unit = w.engine.unit_of_work(&w.authz).await?;
    let created = unit.create_goal(w.create_request("cancelled")).await?;
    let held = w.log.held.notified();
    tokio::select! {
        committed = unit.commit() => panic!("the held commit finished: {committed:?}"),
        () = held => {}
    }
    assert_eq!(w.calls(), 1);
    assert!(w.rows().await?.is_empty());
    assert_eq!(w.head(created.goal_handle.into_inner()).await?, None);
    Ok(())
}

/// A source-scope erase selects no Goal (an erase removes whole series only,
/// never moving a head back), so it leaves every head and tells nothing.
#[tokio::test]
async fn a_source_scope_erase_moves_no_head() -> TestResult {
    let w = World::new("goal_heads_source_erase").await?;
    let created = w.create("kept").await?;
    let started = w
        .transition(created.goal_id, GoalTransitionKind::Start, "start")
        .await?;
    let (rows, calls) = (w.rows().await?, w.calls());
    let source = SourceId::new("dropped-source");
    w.pg.erase_personal_source_scope(
        &EraseAuthorization::new_for_tests(OwnerEraseTarget::PersonalSourceScope {
            user_id: w.user,
            source_id: source.clone(),
            drop_event_id: "dropped".to_owned(),
        }),
        w.user,
        &source,
        w.pg.surfaces(),
    )
    .await?;
    assert_eq!(
        w.head(created.goal_handle.into_inner()).await?,
        Some(started.goal_id.into_inner())
    );
    assert_eq!(w.versions(created.goal_handle.into_inner()).await?, 2);
    assert_eq!((w.rows().await?, w.calls()), (rows, calls));
    Ok(())
}

/// A guest's start whose only read of its Achieved prerequisite lapses after
/// the start guard read it: the edit's own grant still holds, the final
/// prerequisite read refuses the start, and the host never hears of it
/// (`Proxiima.Goals.startAdmitted`, `Proxiima.Goals.headPortCalled`).
/// Renewed, the same request starts the Goal and tells the host once.
#[tokio::test]
async fn a_start_refused_by_a_lapsed_prerequisite_read_tells_the_host_nothing() -> TestResult {
    let w = World::new("goal_heads_lapsed_prerequisite").await?;
    let prerequisite = w.create("prerequisite").await?;
    w.engine
        .mark_goal_achieved(
            &w.authz,
            &GoalMarkAchievedRequest {
                note: None,
                owner: w.owner,
                prior_goal_id: prerequisite.goal_id,
                authorship: GoalAuthorship::User,
                request_id: request_id("prerequisite-done"),
                evidence: Vec::new(),
                author_self_perspective_id: None,
            },
        )
        .await?;
    let dependent = w
        .engine
        .create_goal_from_payload_write(
            &w.authz,
            &GoalCreatePayloadWriteRequest {
                owner: w.owner,
                topology: topology()
                    .with_prerequisites(GoalPrerequisites::new(vec![prerequisite.goal_handle])?),
                payload: payload("dependent"),
                request_id: request_id("dependent"),
                authorship: GoalAuthorship::User,
                author_self_perspective_id: None,
            },
        )
        .await?;
    let series = dependent.goal_handle.into_inner();
    let (guest, authz) = w.guest(dependent.goal_handle).await?;
    w.engine
        .grant_goal_access(
            &w.authz,
            &GoalAudienceGrantInput {
                goal: prerequisite.goal_handle,
                subject: guest.into(),
                role: Role::viewer(),
                expires_at: None,
            },
        )
        .await?;
    // Owned by the test's own role, which no row policy limits: once the
    // start writes its version, past its guard, the guest's read of the
    // prerequisite is over; its grant on the dependent stays.
    for statement in [
        "CREATE TABLE public.lapsing_read (goal uuid NOT NULL, subject uuid NOT NULL)",
        "CREATE FUNCTION public.lapse_prerequisite_read() RETURNS trigger
            LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog AS $$
         BEGIN
             UPDATE proxiima_core.goal_access_grant g
                SET expires_at = statement_timestamp() - interval '1 second'
               FROM public.lapsing_read r
              WHERE g.goal_handle = r.goal AND g.subject_id = r.subject;
             RETURN NEW;
         END $$",
        "CREATE TRIGGER lapse_prerequisite_read AFTER INSERT ON proxiima_core.goal
            FOR EACH ROW EXECUTE FUNCTION public.lapse_prerequisite_read()",
    ] {
        sqlx::query(statement)
            .execute(w.pg.pool_for_tests())
            .await?;
    }
    sqlx::query("INSERT INTO public.lapsing_read VALUES ($1, $2)")
        .bind(prerequisite.goal_handle.into_inner())
        .bind(guest.into_inner())
        .execute(w.pg.pool_for_tests())
        .await?;
    let (rows, calls) = (w.rows().await?, w.calls());

    let refused = w
        .transition_as(
            &authz,
            dependent.goal_id,
            GoalTransitionKind::Start,
            "guest-start",
        )
        .await
        .expect_err("the final prerequisite read refuses the start");
    assert!(
        refused
            .to_string()
            .contains("goal prerequisites are not achieved"),
        "{refused}"
    );
    assert_eq!(w.calls(), calls, "the host never hears of a refused start");
    assert_eq!(w.rows().await?, rows);
    assert_eq!(w.head(series).await?, Some(dependent.goal_id.into_inner()));
    assert_eq!(w.versions(series).await?, 1);
    let read_kept: bool = sqlx::query_scalar(
        "SELECT expires_at IS NULL FROM proxiima_core.goal_access_grant
          WHERE goal_handle = $1 AND subject_id = $2",
    )
    .bind(prerequisite.goal_handle.into_inner())
    .bind(guest.into_inner())
    .fetch_one(w.pg.pool_for_tests())
    .await?;
    assert!(read_kept, "the lapse rolled back with the start");

    sqlx::query("DROP TRIGGER lapse_prerequisite_read ON proxiima_core.goal")
        .execute(w.pg.pool_for_tests())
        .await?;
    let started = w
        .transition_as(
            &authz,
            dependent.goal_id,
            GoalTransitionKind::Start,
            "guest-start",
        )
        .await?;
    assert!(!started.idempotent_replay);
    assert_eq!(w.calls(), calls + 1, "one call for the admitted start");
    let rows = w.rows().await?;
    assert_eq!(
        assert_chained(&rows, series),
        Some(started.goal_id.into_inner())
    );
    Ok(())
}
