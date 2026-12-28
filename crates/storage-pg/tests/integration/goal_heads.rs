//! A host's goal-head port is asked about every move of a Goal series'
//! current head, and storage runs the rows it answers on the transaction
//! that makes the move, and nowhere else (`Proxiima.Goals.headPortCalled`,
//! `Proxiima.Goals.headMoveShape`, `Proxiima.Goals.headPortEnd`,
//! `Proxiima.Goals.headRecordingRuns`, `Proxiima.Goals.headRefusalAnswer`).
#![allow(clippy::too_many_lines)]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use proxiima_core::owner_inverse::{
    EraseAuthorization, OwnerEraseOutcome, OwnerEraseTarget, OwnerExportRecord, OwnerExportTarget,
    OwnerImportError, OwnerImportRefusal,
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
    AuthPath, AuthzContext, Engine, ErrorCode, GoalAudienceGrantInput,
    GoalCreatePayloadWriteRequest, GoalDecomposeRequest, GoalEditPermit, GoalId,
    GoalMarkAchievedRequest, GoalModifyRequest, GoalPrerequisites, GoalTransitionRequest, OwnerId,
    OwnerRoles, PauseReason, PendingWork, ProtocolError, Role, SimpleTextGoalV1, SourceId,
    SpiiceRegistry, StorageError, StorageRule, SystemAuthority, UserId,
};
use proxiima_pg_testkit::DbGuard;
use proxiima_storage_pg::test_fixtures::{create_user, fresh_pg};
use proxiima_storage_pg::{
    GoalHeadRecording, GoalHeadRefusal, GoalHeadStep, PgGoalHeadPort, PgHostStateParticipant,
    PgHostStateSession, PgMigrationStorage, PgPoolConfig, PgStorage, PgTuning,
};
use serde_json::{Map, Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// The host's own log: one row per move, in the order its transactions
/// committed them.
const HEAD_LOG: StateSurfaceName = StateSurfaceName::new("public.goal_head_log");
/// A host table under ordinary owner row policies.
const SCOPED_LOG: StateSurfaceName = StateSurfaceName::new("goal_host.head_log");
/// A table whose columns have defaults.
const DEFAULTS: StateSurfaceName = StateSurfaceName::new("public.head_defaults");
/// A table with a column named `ordinality`.
const ORDINALITY: StateSurfaceName = StateSurfaceName::new("public.head_ordinality");
/// A request table: INSERT only, and its trigger performs the write and
/// stores nothing.
const REQUESTS: StateSurfaceName = StateSurfaceName::new("public.head_request");
/// A table whose CHECK and UNIQUE constraints refuse some rows.
const GUARDED: StateSurfaceName = StateSurfaceName::new("public.head_guarded");
/// A table whose trigger raises the SQLSTATE a row names.
const CONFLICTS: StateSurfaceName = StateSurfaceName::new("public.head_conflict");
/// A table with a nullable, defaulted column `reason`.
const REASONS: StateSurfaceName = StateSurfaceName::new("public.head_reason");
/// A log whose series is unique, checked at commit.
const ONCE: StateSurfaceName = StateSurfaceName::new("public.head_once");
/// A table the participant does not declare.
const UNDECLARED: StateSurfaceName = StateSurfaceName::new("public.head_undeclared");
const DECLARED: &[StateSurfaceName] = &[
    HEAD_LOG, SCOPED_LOG, DEFAULTS, ORDINALITY, REQUESTS, GUARDED, CONFLICTS, REASONS, ONCE,
];

/// The sentence a refusing host gives the step's caller.
const REASON: &str = "the host keeps this series closed";

/// The host's port. It answers one `public.goal_head_log` row per move;
/// `scoped` adds one `goal_host.head_log` row per move, which
/// `null_series_in_second_table` makes break that table's NOT NULL;
/// `undeclared_second` adds a row for a table the participant does not
/// declare; `extra` rows follow; `refuse` refuses the step. It keeps the
/// last step's moves.
#[derive(Default)]
struct Log {
    refuse: AtomicBool,
    scoped: AtomicBool,
    null_series_in_second_table: AtomicBool,
    undeclared_second: AtomicBool,
    extra: Mutex<Vec<(StateSurfaceName, Map<String, Value>)>>,
    last: Mutex<Vec<GoalHeadMove>>,
    calls: AtomicUsize,
}

fn object(value: Value) -> Map<String, Value> {
    let Value::Object(row) = value else {
        panic!("a JSON object: {value}");
    };
    row
}

/// The `public.goal_head_log` row of one move.
fn log_row(head: &GoalHeadMove) -> Map<String, Value> {
    object(json!({
        "owner_id": head.owner.into_inner(),
        "series": head.series.into_inner(),
        "prior_t": head.prior.map(|v| v.goal.into_inner()),
        "prior_state": head.prior.map(|v| v.state.list_label()),
        "current_t": head.current.map(|v| v.goal.into_inner()),
        "current_state": head.current.map(|v| v.state.list_label()),
        "cause": format!("{:?}", head.cause),
    }))
}

impl PgGoalHeadPort for Log {
    fn goal_heads_moved(&self, step: &GoalHeadStep) -> Result<GoalHeadRecording, GoalHeadRefusal> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        *self.last.lock().expect("unpoisoned") = step.moves().to_vec();
        if self.refuse.load(Ordering::SeqCst) {
            return Err(step.refuse(REASON));
        }
        let null_series = self.null_series_in_second_table.load(Ordering::SeqCst);
        let mut recording = GoalHeadRecording::new();
        for head in step.moves() {
            recording.row(HEAD_LOG, log_row(head));
            if self.scoped.load(Ordering::SeqCst) || null_series {
                let series = if null_series {
                    Value::Null
                } else {
                    json!(head.series.into_inner())
                };
                recording.row(
                    SCOPED_LOG,
                    object(json!({
                        "owner_id": head.owner.into_inner(),
                        "series": series,
                        "current_t": head.current.map(|v| v.goal.into_inner()),
                    })),
                );
            }
            if self.undeclared_second.load(Ordering::SeqCst) {
                recording.row(
                    UNDECLARED,
                    object(json!({ "series": head.series.into_inner() })),
                );
            }
        }
        for (table, row) in self.extra.lock().expect("unpoisoned").iter() {
            recording.row(*table, row.clone());
        }
        Ok(recording)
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
        DECLARED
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
            "CREATE TABLE public.head_defaults (
                id bigserial PRIMARY KEY,
                pos integer,
                note text DEFAULT 'kept')",
            "GRANT ALL ON public.head_defaults, public.head_defaults_id_seq TO PUBLIC",
            "CREATE TABLE public.head_ordinality (
                id bigserial PRIMARY KEY,
                ordinality integer NOT NULL,
                label text NOT NULL)",
            "GRANT ALL ON public.head_ordinality, public.head_ordinality_id_seq TO PUBLIC",
            // A request table the step may only insert into: its trigger
            // performs the write elsewhere and keeps no row.
            "CREATE TABLE public.head_request (series uuid NOT NULL)",
            "CREATE TABLE public.head_request_done (series uuid NOT NULL)",
            "CREATE FUNCTION public.perform_head_request() RETURNS trigger
                LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog AS $$
             BEGIN
                 INSERT INTO public.head_request_done VALUES (NEW.series);
                 RETURN NULL;
             END $$",
            "CREATE TRIGGER perform_head_request BEFORE INSERT ON public.head_request
                FOR EACH ROW EXECUTE FUNCTION public.perform_head_request()",
            "REVOKE ALL ON public.head_request FROM PUBLIC",
            "GRANT INSERT ON public.head_request TO PUBLIC",
            "CREATE TABLE public.head_guarded (
                code text NOT NULL CHECK (code <> 'refused'),
                key integer UNIQUE)",
            "GRANT ALL ON public.head_guarded TO PUBLIC",
            "CREATE TABLE public.head_conflict (sqlstate text NOT NULL)",
            "CREATE FUNCTION public.raise_head_conflict() RETURNS trigger
                LANGUAGE plpgsql SET search_path = pg_catalog AS $$
             BEGIN
                 RAISE EXCEPTION 'a conflict in the host table' USING ERRCODE = NEW.sqlstate;
             END $$",
            "CREATE TRIGGER raise_head_conflict BEFORE INSERT ON public.head_conflict
                FOR EACH ROW EXECUTE FUNCTION public.raise_head_conflict()",
            "GRANT ALL ON public.head_conflict TO PUBLIC",
            "CREATE TABLE public.head_reason (id bigserial PRIMARY KEY, reason text DEFAULT 'unknown')",
            "GRANT ALL ON public.head_reason, public.head_reason_id_seq TO PUBLIC",
            "CREATE TABLE public.head_once (
                series uuid NOT NULL,
                UNIQUE (series) DEFERRABLE INITIALLY DEFERRED)",
            "GRANT ALL ON public.head_once TO PUBLIC",
            "CREATE TABLE public.head_undeclared (series uuid NOT NULL)",
            "GRANT ALL ON public.head_undeclared TO PUBLIC",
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

    /// The newest log row's position: rows past it are the ones a later step
    /// left.
    async fn log_baseline(&self) -> TestResult<i64> {
        Ok(
            sqlx::query_scalar("SELECT coalesce(max(seq), 0) FROM public.goal_head_log")
                .fetch_one(self.pg.pool_for_tests())
                .await?,
        )
    }

    /// The log rows past `baseline`, as a separate connection reads them
    /// once the step has ended: what of the step survived it.
    async fn log_since(&self, baseline: i64) -> TestResult<Vec<Row>> {
        Ok(sqlx::query_as(
            "SELECT series, prior_t, prior_state, current_t, current_state, cause
               FROM public.goal_head_log WHERE seq > $1 ORDER BY seq",
        )
        .bind(baseline)
        .fetch_all(self.pg.pool_for_tests())
        .await?)
    }

    /// How far the log's sequence has gone. A sequence is not
    /// transactional: it moves for an insert that later rolls back, so it
    /// witnesses an attempted insert whatever became of it.
    async fn log_sequence(&self) -> TestResult<i64> {
        Ok(sqlx::query_scalar(
            "SELECT CASE WHEN is_called THEN last_value ELSE 0 END
               FROM public.goal_head_log_seq_seq",
        )
        .fetch_one(self.pg.pool_for_tests())
        .await?)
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
    ) -> Result<GoalWriteOutcome, StorageError> {
        let registry = SpiiceRegistry::new().freeze_or_panic_for_tests();
        let permit = OwnerWritePermit::admin_for_tests(self.owner);
        self.pg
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
                &proxiima_core::WriteSpaces::declined(),
                GoalEditPermit::Owner(&permit),
            )
            .await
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

    async fn erase(&self) -> Result<OwnerEraseOutcome, StorageError> {
        self.pg
            .erase_personal_owner(
                &EraseAuthorization::new_for_tests(OwnerEraseTarget::PersonalOwner {
                    user_id: self.user,
                    drop_event_id: "dropped".to_owned(),
                }),
                self.user,
                self.pg.surfaces(),
            )
            .await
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

/// A port's refusal rolls the write back and reaches its caller by name:
/// the storage rule with the host's sentence straight through storage, and
/// `invalid_argument` on `goal` with that sentence through the engine
/// (`Proxiima.Goals.only_a_head_refusal_ends_refused`).
#[tokio::test]
async fn a_refusing_port_rolls_back_the_move_and_refuses_the_write_by_name() -> TestResult {
    let w = World::new("goal_heads_rollback").await?;
    let created = w.create("rolled-back").await?;
    let series = created.goal_handle.into_inner();
    let baseline = w.log_baseline().await?;

    w.log.refuse.store(true, Ordering::SeqCst);
    let direct = w
        .transition_direct(created.goal_id, GoalTransitionKind::Start, "start")
        .await;
    let Err(StorageError::Refused {
        rule: StorageRule::GoalHeadRefused,
        detail,
    }) = direct
    else {
        panic!("storage refuses by the rule: {direct:?}");
    };
    assert_eq!(detail, REASON);
    let refused = w
        .transition(created.goal_id, GoalTransitionKind::Start, "start")
        .await
        .expect_err("the host's refusal refuses the write");
    let expected = ProtocolError::invalid_argument("goal", REASON);
    assert_eq!(
        (refused.code, refused.message.as_str()),
        (expected.code, expected.message.as_str())
    );
    assert_eq!(w.calls(), 3, "the set and the two refused starts");
    assert_eq!(w.head(series).await?, Some(created.goal_id.into_inner()));
    assert_eq!(w.versions(series).await?, 1, "no version was added");
    assert!(
        w.log_since(baseline).await?.is_empty(),
        "the host recorded nothing"
    );

    // The same request runs fresh once the host takes it: nothing of the
    // refused attempt is replayed.
    w.log.refuse.store(false, Ordering::SeqCst);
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

/// An erasure the port refuses answers the storage rule, not an internal
/// fault, and keeps every series and the host's log.
#[tokio::test]
async fn a_refusing_port_refuses_the_erase_by_name() -> TestResult {
    let w = World::new("goal_heads_erase_rollback").await?;
    let created = w.create("kept").await?;
    let baseline = w.log_baseline().await?;
    w.log.refuse.store(true, Ordering::SeqCst);
    let refused = w.erase().await;
    let Err(StorageError::Refused {
        rule: StorageRule::GoalHeadRefused,
        detail,
    }) = refused
    else {
        panic!("the erase is refused by the rule: {refused:?}");
    };
    assert_eq!(detail, REASON);
    assert_eq!(
        w.head(created.goal_handle.into_inner()).await?,
        Some(created.goal_id.into_inner())
    );
    assert!(w.log_since(baseline).await?.is_empty());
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

/// Storage runs the port's rows on the step's own transaction, role and
/// scope: a host table under ordinary owner row policies takes the owner's
/// own moves.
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
/// of the owner's in an ordinary owner table: the insert storage runs for
/// the host is refused there, and the failure takes the edit with it.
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
    assert_eq!(w.calls(), calls + 1, "refused after the host answered");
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
async fn a_refusing_port_refuses_the_units_commit_by_name() -> TestResult {
    let w = World::new("goal_heads_unit_fail").await?;
    w.log.refuse.store(true, Ordering::SeqCst);
    let mut unit = w.engine.unit_of_work(&w.authz).await?;
    let created = unit.create_goal(w.create_request("refused")).await?;
    let refused = unit
        .commit()
        .await
        .expect_err("the host's refusal refuses the commit");
    let expected = ProtocolError::invalid_argument("goal", REASON);
    assert_eq!(
        (refused.code, refused.message.as_str()),
        (expected.code, expected.message.as_str())
    );
    assert_eq!(w.calls(), 1);
    assert!(w.rows().await?.is_empty(), "the host recorded nothing");
    assert_eq!(w.head(created.goal_handle.into_inner()).await?, None);
    Ok(())
}

/// A commit dropped while storage runs the host's rows leaves nothing: the
/// recording waits on a lock another connection holds on the host's table,
/// and the transaction goes with the dropped future.
#[tokio::test]
async fn a_commit_cancelled_inside_the_recording_keeps_nothing() -> TestResult {
    let w = World::new("goal_heads_unit_cancel").await?;
    let pool = w.pg.pool_for_tests();
    let mut unit = w.engine.unit_of_work(&w.authz).await?;
    let created = unit.create_goal(w.create_request("cancelled")).await?;
    let mut locker = pool.begin().await?;
    sqlx::query("LOCK TABLE public.goal_head_log IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *locker)
        .await?;
    let locker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *locker)
        .await?;
    let mut commit = Box::pin(unit.commit());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        tokio::select! {
            committed = &mut commit => panic!("the blocked commit finished: {committed:?}"),
            () = tokio::time::sleep(Duration::from_millis(20)) => {}
        }
        let waiting: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1 FROM pg_locks
                  WHERE locktype = 'relation' AND NOT granted
                    AND relation = 'public.goal_head_log'::regclass
                    AND $1 = ANY (pg_blocking_pids(pid)))",
        )
        .bind(locker_pid)
        .fetch_one(pool)
        .await?;
        if waiting {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the recording never waited on the host's table"
        );
    }
    assert_eq!(w.calls(), 1, "the port answered before the recording ran");
    drop(commit);
    locker.rollback().await?;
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

/// How a head-moving step ran in a fresh store: one start of a Goal straight
/// through storage, with what the host's log held before it.
struct Step {
    w: World,
    created: GoalWriteOutcome,
    baseline: i64,
    sequence: i64,
    result: Result<GoalWriteOutcome, StorageError>,
}

/// The step a scenario of `Proxiima.Goals.HeadPortAnswer` runs.
#[derive(Debug, Clone, Copy)]
enum Scenario {
    /// The port accepts and everything after it succeeds.
    Recorded,
    /// The port accepts, storage runs its rows, then a deferred check of the
    /// step fails at commit.
    RolledBack,
    /// The port accepts and its second table's insert fails after the
    /// first ran.
    Unrecorded,
    /// The port refuses.
    Refused,
}

impl Scenario {
    fn of(answer: &str) -> Self {
        match answer {
            "recorded" => Self::Recorded,
            "rolledBack" => Self::RolledBack,
            "unrecorded" => Self::Unrecorded,
            "refused" => Self::Refused,
            other => panic!("unknown head port answer {other}"),
        }
    }

    async fn run(self, prefix: &str) -> TestResult<Step> {
        let w = World::new(prefix).await?;
        let created = w.create("scenario").await?;
        match self {
            Self::Recorded => {}
            Self::RolledBack => install_late_failure(&w).await?,
            Self::Unrecorded => w
                .log
                .null_series_in_second_table
                .store(true, Ordering::SeqCst),
            Self::Refused => w.log.refuse.store(true, Ordering::SeqCst),
        }
        let (baseline, sequence) = (w.log_baseline().await?, w.log_sequence().await?);
        let result = w
            .transition_direct(created.goal_id, GoalTransitionKind::Start, "start")
            .await;
        Ok(Step {
            w,
            created,
            baseline,
            sequence,
            result,
        })
    }
}

impl Step {
    fn series(&self) -> Uuid {
        self.created.goal_handle.into_inner()
    }

    /// How the step ended (`Proxiima.Goals.HeadStepEnd`): committed when
    /// the head moved, refused by the host's rule, failed by any other error.
    async fn end(&self) -> TestResult<&'static str> {
        let head = self.w.head(self.series()).await?;
        Ok(match &self.result {
            Ok(moved) => {
                assert_eq!(head, Some(moved.goal_id.into_inner()), "the head moved");
                "committed"
            }
            Err(error) => {
                assert_eq!(head, Some(self.created.goal_id.into_inner()), "{error}");
                assert_eq!(self.w.versions(self.series()).await?, 1, "{error}");
                match error {
                    StorageError::Refused {
                        rule: StorageRule::GoalHeadRefused,
                        ..
                    } => "refused",
                    _ => "failed",
                }
            }
        })
    }

    /// Where the host's rows were written (`Proxiima.Goals.HeadTransaction`):
    /// none when no insert was attempted; the step's transaction when one
    /// was and nothing of it is visible unless the step committed
    /// (`Proxiima.Goals.survivesStep`); elsewhere when a row outlived a step
    /// that did not commit.
    async fn recording(&self) -> TestResult<Option<&'static str>> {
        let attempted = self.w.log_sequence().await? > self.sequence;
        let kept = self.w.log_since(self.baseline).await?;
        Ok(match (attempted, self.result.is_ok(), kept.is_empty()) {
            (false, _, true) => None,
            (true, true, false) | (true, false, true) => Some("step"),
            (_, false, false) => Some("elsewhere"),
            (false, _, false) | (true, true, true) => {
                panic!("a log the step cannot explain: {kept:?}")
            }
        })
    }
}

/// A deferred check on the head row that fails every commit of a move: it
/// names `late_failure_after_recording` when it sees the host's row for
/// the new head, which only the transaction that inserted it can see before
/// it commits, and another name when it does not. It fires at the commit's
/// `SET CONSTRAINTS ALL IMMEDIATE`, after the recording. Test-only DDL in
/// the test's own database.
async fn install_late_failure(w: &World) -> TestResult {
    for statement in [
        "CREATE FUNCTION public.fail_after_recording() RETURNS trigger
            LANGUAGE plpgsql SET search_path = pg_catalog AS $$
         BEGIN
             IF EXISTS (SELECT 1 FROM public.goal_head_log
                         WHERE series = NEW.handle AND current_t = NEW.t) THEN
                 RAISE EXCEPTION 'a late check failed'
                     USING ERRCODE = 'check_violation',
                           CONSTRAINT = 'late_failure_after_recording';
             END IF;
             RAISE EXCEPTION 'a late check failed'
                 USING ERRCODE = 'check_violation',
                       CONSTRAINT = 'late_failure_without_recording';
         END $$",
        "CREATE CONSTRAINT TRIGGER fail_after_recording
            AFTER UPDATE ON proxiima_core.goal_head
            DEFERRABLE INITIALLY DEFERRED
            FOR EACH ROW EXECUTE FUNCTION public.fail_after_recording()",
    ] {
        sqlx::query(statement)
            .execute(w.pg.pool_for_tests())
            .await?;
    }
    Ok(())
}

/// An accepted recording is visible to another connection once the step
/// commits, and was written on the transaction that moved the head: a
/// deferred observer on the head row, which fires at the commit after the
/// recording, saw the host's uncommitted row, which only the transaction
/// that inserted it can see. (The head row is written under a savepoint, so
/// the two rows' `xmin` differ and cannot show this.)
#[tokio::test]
async fn an_accepted_recording_commits_with_the_move() -> TestResult {
    let w = World::new("goal_heads_accepted").await?;
    let created = w.create("accepted").await?;
    for statement in [
        "CREATE TABLE public.head_seen (handle uuid NOT NULL, saw_row boolean NOT NULL)",
        "GRANT ALL ON public.head_seen TO PUBLIC",
        "CREATE FUNCTION public.observe_recording() RETURNS trigger
            LANGUAGE plpgsql SET search_path = pg_catalog AS $$
         BEGIN
             INSERT INTO public.head_seen
             SELECT NEW.handle, EXISTS (SELECT 1 FROM public.goal_head_log
                                         WHERE series = NEW.handle AND current_t = NEW.t);
             RETURN NULL;
         END $$",
        "CREATE CONSTRAINT TRIGGER observe_recording
            AFTER UPDATE ON proxiima_core.goal_head
            DEFERRABLE INITIALLY DEFERRED
            FOR EACH ROW EXECUTE FUNCTION public.observe_recording()",
    ] {
        sqlx::query(statement)
            .execute(w.pg.pool_for_tests())
            .await?;
    }
    let baseline = w.log_baseline().await?;
    let started = w
        .transition_direct(created.goal_id, GoalTransitionKind::Start, "start")
        .await?;
    let series = created.goal_handle.into_inner();
    let seen: Vec<(Uuid, bool)> = sqlx::query_as("SELECT handle, saw_row FROM public.head_seen")
        .fetch_all(w.pg.pool_for_tests())
        .await?;
    assert_eq!(
        seen,
        vec![(series, true)],
        "the step's own transaction held the host's row"
    );
    assert_eq!(
        w.log_since(baseline).await?,
        vec![(
            series,
            Some(created.goal_id.into_inner()),
            Some("Active".to_owned()),
            Some(started.goal_id.into_inner()),
            Some("InProgress".to_owned()),
            "Write(Start)".to_owned(),
        )]
    );
    Ok(())
}

/// The same-transaction proof: storage ran the host's row, the deferred
/// check saw it from inside the step, and its failure took the row with the
/// move (`Proxiima.Goals.head_recording_shares_the_moves_fate`).
#[tokio::test]
async fn a_late_failure_rolls_back_an_accepted_recording() -> TestResult {
    let step = Scenario::RolledBack.run("goal_heads_late_failure").await?;
    let Err(error) = &step.result else {
        panic!("the late check fails the commit");
    };
    assert!(
        error.to_string().contains("late_failure_after_recording"),
        "the check saw the host's row on the step's transaction: {error}"
    );
    assert_eq!(step.w.calls(), 2, "the set and the start");
    assert_eq!(step.end().await?, "failed");
    assert!(step.w.log_since(step.baseline).await?.is_empty());
    assert!(
        step.w.log_sequence().await? > step.sequence,
        "the row was inserted"
    );
    Ok(())
}

/// The host's first row is inserted, its second breaks NOT NULL in another
/// table: two statements, and the failure of the second takes the first.
/// The store's own error reaches the caller, not the host's refusal.
#[tokio::test]
async fn rows_stored_before_a_failed_recording_roll_back_with_the_move() -> TestResult {
    let step = Scenario::Unrecorded
        .run("goal_heads_second_statement")
        .await?;
    let Err(error) = &step.result else {
        panic!("the second insert fails the step");
    };
    assert!(error.to_string().contains("23502"), "{error}");
    assert!(
        !matches!(
            error,
            StorageError::Refused {
                rule: StorageRule::GoalHeadRefused,
                ..
            }
        ),
        "{error:?}"
    );
    assert_eq!(step.end().await?, "failed");
    assert!(step.w.log_since(step.baseline).await?.is_empty());
    assert!(step.w.scoped_rows().await?.is_empty());
    assert!(
        step.w.log_sequence().await? > step.sequence,
        "the first insert ran"
    );
    Ok(())
}

/// The planted wrong effect: one log row for exactly the refused move,
/// committed through a connection of its own, which is what a recording
/// outside the step would leave. The check every rollback test relies on
/// reports it, though the head and its versions show nothing
/// (`Proxiima.Goals.a_write_elsewhere_outlives_a_rolled_back_step`).
#[tokio::test]
async fn the_rollback_check_rejects_an_independently_committed_move() -> TestResult {
    let step = Scenario::Refused.run("goal_heads_planted").await?;
    let attempted = *step
        .w
        .log
        .last
        .lock()
        .expect("unpoisoned")
        .first()
        .expect("the port saw the refused move");
    sqlx::query(
        "INSERT INTO public.goal_head_log
            (owner_id, series, prior_t, prior_state, current_t, current_state, cause)
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(attempted.owner.into_inner())
    .bind(attempted.series.into_inner())
    .bind(attempted.prior.map(|v| v.goal.into_inner()))
    .bind(attempted.prior.map(|v| v.state.list_label()))
    .bind(attempted.current.map(|v| v.goal.into_inner()))
    .bind(attempted.current.map(|v| v.state.list_label()))
    .bind(format!("{:?}", attempted.cause))
    .execute(step.w.pg.pool_for_tests())
    .await?;
    assert_eq!(
        step.end().await?,
        "refused",
        "head and versions show nothing"
    );
    assert_eq!(
        step.w.log_since(step.baseline).await?,
        vec![(
            step.series(),
            attempted.prior.map(|v| v.goal.into_inner()),
            attempted.prior.map(|v| v.state.list_label().to_owned()),
            attempted.current.map(|v| v.goal.into_inner()),
            attempted.current.map(|v| v.state.list_label().to_owned()),
            format!("{:?}", attempted.cause),
        )],
        "the check sees the row that outlived the step"
    );
    assert_eq!(step.recording().await?, Some("elsewhere"));
    Ok(())
}

/// A row for a table the participant does not declare fails the step before
/// storage runs any insert, the declared one before it included.
#[tokio::test]
async fn a_recording_into_an_undeclared_table_fails_the_step() -> TestResult {
    let w = World::new("goal_heads_undeclared").await?;
    let created = w.create("undeclared").await?;
    w.log.undeclared_second.store(true, Ordering::SeqCst);
    let sequence = w.log_sequence().await?;
    let failed = w
        .transition_direct(created.goal_id, GoalTransitionKind::Start, "start")
        .await;
    let Err(StorageError::Internal(message)) = &failed else {
        panic!("an undeclared table is an internal fault: {failed:?}");
    };
    assert!(message.contains(UNDECLARED.as_str()), "{message}");
    assert_eq!(
        w.head(created.goal_handle.into_inner()).await?,
        Some(created.goal_id.into_inner())
    );
    assert_eq!(w.log_sequence().await?, sequence, "no insert was attempted");
    Ok(())
}

/// Start `w`'s Goal with `rows` recorded after the log row.
async fn start_recording(
    w: &World,
    rows: Vec<(StateSurfaceName, Map<String, Value>)>,
) -> TestResult<GoalWriteOutcome> {
    let created = w.create("recorded").await?;
    *w.log.extra.lock().expect("unpoisoned") = rows;
    Ok(
        w.transition_direct(created.goal_id, GoalTransitionKind::Start, "start")
            .await?,
    )
}

/// Adjacent rows of one table with different keys keep what each states: a
/// value it gives, the default for a column it leaves out, NULL for a JSON
/// `null`.
#[tokio::test]
async fn mixed_columns_keep_defaults_and_nulls() -> TestResult {
    let w = World::new("goal_heads_mixed_columns").await?;
    start_recording(
        &w,
        vec![
            (DEFAULTS, object(json!({ "pos": 1, "note": "given" }))),
            (DEFAULTS, object(json!({ "pos": 2 }))),
            (DEFAULTS, object(json!({ "pos": 3, "note": null }))),
        ],
    )
    .await?;
    let stored: Vec<(Option<i32>, Option<String>)> =
        sqlx::query_as("SELECT pos, note FROM public.head_defaults ORDER BY id")
            .fetch_all(w.pg.pool_for_tests())
            .await?;
    assert_eq!(
        stored,
        vec![
            (Some(1), Some("given".to_owned())),
            (Some(2), Some("kept".to_owned())),
            (Some(3), None),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn an_empty_row_takes_every_default() -> TestResult {
    let w = World::new("goal_heads_empty_row").await?;
    start_recording(&w, vec![(DEFAULTS, Map::new()), (DEFAULTS, Map::new())]).await?;
    let stored: Vec<(Option<i32>, Option<String>)> =
        sqlx::query_as("SELECT pos, note FROM public.head_defaults ORDER BY id")
            .fetch_all(w.pg.pool_for_tests())
            .await?;
    assert_eq!(stored, vec![(None, Some("kept".to_owned())); 2]);
    Ok(())
}

#[tokio::test]
async fn a_column_named_ordinality_keeps_its_values_and_order() -> TestResult {
    let w = World::new("goal_heads_ordinality").await?;
    start_recording(
        &w,
        [(30, "first"), (10, "second"), (20, "third")]
            .into_iter()
            .map(|(ordinality, label)| {
                (
                    ORDINALITY,
                    object(json!({ "ordinality": ordinality, "label": label })),
                )
            })
            .collect(),
    )
    .await?;
    let stored: Vec<(i32, String)> =
        sqlx::query_as("SELECT ordinality, label FROM public.head_ordinality ORDER BY id")
            .fetch_all(w.pg.pool_for_tests())
            .await?;
    assert_eq!(
        stored,
        vec![
            (30, "first".to_owned()),
            (10, "second".to_owned()),
            (20, "third".to_owned()),
        ]
    );
    Ok(())
}

/// A request table the step may only insert into, whose trigger performs the
/// write and stores nothing: the insert needs no other right, and a row the
/// table does not keep is an acceptance.
#[tokio::test]
async fn a_request_table_that_stores_no_row_accepts_the_move() -> TestResult {
    let w = World::new("goal_heads_request_table").await?;
    let series = Uuid::now_v7();
    let started =
        start_recording(&w, vec![(REQUESTS, object(json!({ "series": series })))]).await?;
    assert_eq!(
        w.head(started.goal_handle.into_inner()).await?,
        Some(started.goal_id.into_inner())
    );
    let kept: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM public.head_request")
        .fetch_one(w.pg.pool_for_tests())
        .await?;
    let performed: Vec<Uuid> = sqlx::query_scalar("SELECT series FROM public.head_request_done")
        .fetch_all(w.pg.pool_for_tests())
        .await?;
    assert_eq!((kept, performed), (0, vec![series]));
    Ok(())
}

/// A participant that counts how often its declared tables are read.
struct CountingHost {
    reads: Arc<AtomicUsize>,
    log: Arc<Log>,
}

#[async_trait::async_trait]
impl PgHostStateParticipant for CountingHost {
    fn participant_id(&self) -> HostStateParticipantId {
        HostStateParticipantId::new("goal-head-log")
    }

    fn declared_tables(&self) -> &'static [StateSurfaceName] {
        self.reads.fetch_add(1, Ordering::SeqCst);
        DECLARED
    }

    fn goal_head_port(&self) -> Option<Arc<dyn PgGoalHeadPort>> {
        Some(self.log.clone())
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

/// Each registration reads the participant's declared tables once, and the
/// port's rows are checked against that read.
#[tokio::test]
async fn registration_reads_the_declared_tables_once() -> TestResult {
    let (pg, db) = fresh_pg("goal_heads_registration").await;
    let reads = Arc::new(AtomicUsize::new(0));
    let host = Arc::new(CountingHost {
        reads: reads.clone(),
        log: Arc::new(Log::default()),
    });
    let pg = pg.with_host_state_participant(host.clone());
    assert_eq!(reads.load(Ordering::SeqCst), 1, "the serving store");
    assert!(format!("{:?}", pg.goal_heads()).contains("true"));
    let migration = PgMigrationStorage::connect_with_config(
        &proxiima_pg_testkit::db_url(db.name()),
        PgPoolConfig::default(),
        PgTuning::default(),
    )
    .await?
    .with_host_state_participant(host.as_ref());
    assert_eq!(reads.load(Ordering::SeqCst), 2, "the migration store");
    assert!(format!("{:?}", migration.goal_heads()).contains("true"));
    Ok(())
}

/// An import the port refuses is refused by name among the import's own
/// refusals, holds none of the stream's series, and imports once the host
/// takes it.
#[tokio::test]
async fn a_refusing_port_refuses_the_import_by_name() -> TestResult {
    let source = World::with_port("goal_heads_import_refusal_a", false).await?;
    let first = source.create("first").await?;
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
    let receiving = World::new("goal_heads_import_refusal_b").await?;
    let operator = AuthzContext::for_system(
        &receiving.witness,
        OwnerRoles::empty_for_subject(UserId::new(Uuid::now_v7())),
    );
    receiving.log.refuse.store(true, Ordering::SeqCst);
    let refused = receiving
        .engine
        .import_owner(&operator, &mut stream.as_slice())
        .await;
    let Err(OwnerImportError::Refused(OwnerImportRefusal::GoalHeadsRefused { detail })) = refused
    else {
        panic!("the import names the host's refusal: {refused:?}");
    };
    assert_eq!(detail, REASON);
    assert_eq!(receiving.head(first.goal_handle.into_inner()).await?, None);
    assert!(receiving.rows().await?.is_empty());

    receiving.log.refuse.store(false, Ordering::SeqCst);
    receiving
        .engine
        .import_owner(&operator, &mut stream.as_slice())
        .await?;
    assert_eq!(
        receiving.head(first.goal_handle.into_inner()).await?,
        Some(first.goal_id.into_inner())
    );
    assert_eq!(receiving.calls(), 2, "the refused import and the one taken");
    Ok(())
}

/// What a protocol answer says about a port's refusal: the rule's answer
/// carries the host's sentence on `goal`.
fn protocol_answer(error: &ProtocolError) -> &'static str {
    let rule = ProtocolError::invalid_argument("goal", REASON);
    if (error.code, error.message.as_str()) == (rule.code, rule.message.as_str()) {
        "rule"
    } else if error.code == ErrorCode::Internal {
        "internal"
    } else {
        panic!("an answer that is neither the rule nor internal: {error:?}")
    }
}

/// What a storage answer says about a port's refusal.
fn storage_answer(error: &StorageError) -> &'static str {
    match error {
        StorageError::Refused {
            rule: StorageRule::GoalHeadRefused,
            detail,
        } => {
            assert_eq!(detail, REASON);
            "rule"
        }
        StorageError::Internal(_) => "internal",
        other => panic!("an answer that is neither the rule nor internal: {other:?}"),
    }
}

/// `Proxiima.Goals.headRefusalAnswer`, replayed: every head-moving step
/// meets a refusing port and its caller is answered as the ledger says
/// (`Proxiima.Goals.no_head_refusal_is_internal`,
/// `Proxiima.Goals.only_an_import_names_the_refusal_its_own`). The
/// evolution row is replayed by the facade's schema evolution suite.
#[tokio::test]
async fn head_refusals_match_ledger_vectors() -> TestResult {
    let vectors: Value =
        serde_json::from_str(include_str!("../../../core/tests/ledger_vectors.json"))?;
    let rows = vectors["Proxiima.Goals.headRefusalAnswer"]
        .as_array()
        .expect("the head refusal table");
    assert_eq!(rows.len(), 13);

    let source = World::with_port("goal_heads_refusal_vectors_a", false).await?;
    source.create("imported").await?;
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

    let w = World::new("goal_heads_refusal_vectors").await?;
    let active = w.create("active").await?.goal_id;
    let in_progress = w.create("in-progress").await?.goal_id;
    let in_progress = w
        .transition(in_progress, GoalTransitionKind::Start, "start")
        .await?
        .goal_id;
    let paused = w.create("paused").await?.goal_id;
    let paused = w
        .transition(paused, pause(PendingWork::Keep), "pause")
        .await?
        .goal_id;
    let operator = AuthzContext::for_system(
        &w.witness,
        OwnerRoles::empty_for_subject(UserId::new(Uuid::now_v7())),
    );
    w.log.refuse.store(true, Ordering::SeqCst);

    let mut replayed = 0;
    for row in rows {
        let cause = row["in"][0].to_string();
        let refused = |result: Result<GoalWriteOutcome, ProtocolError>| {
            protocol_answer(&result.expect_err("the port refuses the write"))
        };
        let answer = match cause.as_str() {
            r#"{"write":["set"]}"# => protocol_answer(
                &w.create("refused-set")
                    .await
                    .expect_err("the port refuses the set")
                    .downcast::<ProtocolError>()
                    .expect("a protocol answer"),
            ),
            r#"{"write":["decompose"]}"# => protocol_answer(
                &w.engine
                    .decompose_goal(
                        &w.authz,
                        &GoalDecomposeRequest {
                            owner: w.owner,
                            parent_goal_id: active,
                            authorship: GoalAuthorship::User,
                            topology: topology(),
                            children: ChildGoalDrafts::new(vec![ChildGoalDraft {
                                prerequisites: GoalPrerequisites::default(),
                                payload: payload("child"),
                                evidence: Vec::new(),
                                request_id: request_id("refused-child"),
                            }])
                            .expect("one child"),
                            author_self_perspective_id: None,
                        },
                    )
                    .await
                    .expect_err("the port refuses the decomposition"),
            ),
            r#"{"write":["modify"]}"# => refused(
                w.engine
                    .modify_goal(
                        &w.authz,
                        &GoalModifyRequest {
                            prerequisites: None,
                            owner: w.owner,
                            prior_goal_id: active,
                            replacement: payload("modified"),
                            authorship: GoalAuthorship::User,
                            request_id: request_id("refused-modify"),
                            evidence: None,
                            motivated_by: None,
                            author_self_perspective_id: None,
                        },
                    )
                    .await,
            ),
            r#"{"write":["start"]}"# => refused(
                w.transition(active, GoalTransitionKind::Start, "refused")
                    .await,
            ),
            r#"{"write":["release"]}"# => refused(
                w.transition(in_progress, GoalTransitionKind::Release, "refused")
                    .await,
            ),
            r#"{"write":[{"pause":["keep"]}]}"# => refused(
                w.transition(active, pause(PendingWork::Keep), "refused")
                    .await,
            ),
            r#"{"write":[{"pause":["discard"]}]}"# => refused(
                w.transition(active, pause(PendingWork::Discard), "refused")
                    .await,
            ),
            r#"{"write":["resume"]}"# => refused(
                w.transition(paused, GoalTransitionKind::Resume, "refused")
                    .await,
            ),
            r#"{"write":["achieve"]}"# => refused(
                w.engine
                    .mark_goal_achieved(
                        &w.authz,
                        &GoalMarkAchievedRequest {
                            note: None,
                            owner: w.owner,
                            prior_goal_id: active,
                            authorship: GoalAuthorship::User,
                            request_id: request_id("refused-achieve"),
                            evidence: Vec::new(),
                            author_self_perspective_id: None,
                        },
                    )
                    .await,
            ),
            r#"{"write":["abandon"]}"# => refused(
                w.transition(
                    active,
                    GoalTransitionKind::Abandon { note: None },
                    "refused",
                )
                .await,
            ),
            r#""import""# => match w
                .engine
                .import_owner(&operator, &mut stream.as_slice())
                .await
            {
                Err(OwnerImportError::Refused(OwnerImportRefusal::GoalHeadsRefused { detail })) => {
                    assert_eq!(detail, REASON);
                    "importRefusal"
                }
                Err(OwnerImportError::Refused(other)) => panic!("another refusal: {other:?}"),
                Err(other) => protocol_answer(&ProtocolError::internal(other.to_string())),
                Ok(imported) => panic!("the port refuses the import: {imported:?}"),
            },
            r#""evolution""# => continue,
            r#""erasure""# => {
                storage_answer(&w.erase().await.expect_err("the port refuses the erase"))
            }
            other => panic!("unknown head cause {other}"),
        };
        assert_eq!(answer, row["out"], "{cause}");
        replayed += 1;
    }
    assert_eq!(replayed, 12);
    assert_eq!(
        w.calls(),
        5 + 12,
        "three sets, two transitions, and each refused step"
    );
    Ok(())
}

/// `Proxiima.Goals.headPortEnd` and `Proxiima.Goals.headRecordingRuns`,
/// replayed: each answer of a port, observed in its own step, ends the step
/// and places the host's rows as the ledger says
/// (`Proxiima.Goals.HeadStepEnd.commits`,
/// `Proxiima.Goals.head_recording_stays_on_the_step`,
/// `Proxiima.Goals.only_a_head_refusal_records_nothing`).
#[tokio::test]
async fn head_port_ends_match_ledger_vectors() -> TestResult {
    let vectors: Value =
        serde_json::from_str(include_str!("../../../core/tests/ledger_vectors.json"))?;
    let ends = vectors["Proxiima.Goals.headPortEnd"]
        .as_array()
        .expect("the head port end table");
    let runs = vectors["Proxiima.Goals.headRecordingRuns"]
        .as_array()
        .expect("the head recording table");
    assert_eq!((ends.len(), runs.len()), (4, 4));
    for (end, run) in ends.iter().zip(runs) {
        assert_eq!(end["in"], run["in"]);
        let answer = end["in"][0].as_str().expect("an answer");
        let step = Scenario::of(answer)
            .run(&format!("goal_heads_end_{}", answer.to_lowercase()))
            .await?;
        assert_eq!(step.end().await?, end["out"], "{answer}");
        assert_eq!(
            step.recording().await?.map_or(Value::Null, Value::from),
            run["out"],
            "{answer}"
        );
    }
    Ok(())
}

/// A row the database refuses in a declared host table fails the step as a
/// store fault naming its SQLSTATE: `Unavailable` straight through storage,
/// an internal fault through the engine, as a port that answered
/// `Unavailable` for its own inserts gave before. It is not the caller's
/// input (`ConstraintViolation`, `Conflict`) and not a refusal.
#[tokio::test]
async fn a_recording_the_database_refuses_fails_the_step_as_unavailable() -> TestResult {
    for (constraint, sqlstate, rows) in [
        (
            "check",
            "23514",
            vec![json!({ "code": "refused", "key": 1 })],
        ),
        (
            "unique",
            "23505",
            vec![
                json!({ "code": "first", "key": 1 }),
                json!({ "code": "second", "key": 1 }),
            ],
        ),
    ] {
        let w = World::new(&format!("goal_heads_refused_row_{constraint}")).await?;
        let created = w.create("guarded").await?;
        let series = created.goal_handle.into_inner();
        *w.log.extra.lock().expect("unpoisoned") =
            rows.into_iter().map(|row| (GUARDED, object(row))).collect();
        let baseline = w.log_baseline().await?;
        let direct = w
            .transition_direct(created.goal_id, GoalTransitionKind::Start, "start")
            .await;
        let Err(StorageError::Unavailable(message)) = &direct else {
            panic!("{constraint}: a store fault, not the caller's input: {direct:?}");
        };
        assert!(message.contains(sqlstate), "{constraint}: {message}");
        let engine = w
            .transition(created.goal_id, GoalTransitionKind::Start, "start")
            .await
            .expect_err("the refused row fails the write");
        assert_eq!(engine.code, ErrorCode::Internal, "{constraint}: {engine:?}");
        assert_eq!(w.head(series).await?, Some(created.goal_id.into_inner()));
        assert_eq!(w.versions(series).await?, 1);
        assert!(w.log_since(baseline).await?.is_empty(), "{constraint}");
        let kept: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM public.head_guarded")
            .fetch_one(w.pg.pool_for_tests())
            .await?;
        assert_eq!(kept, 0, "{constraint}");
    }
    Ok(())
}

/// A deadlock or serialization failure raised by a host table's trigger
/// fails the step as `Unavailable` once: the step's bounded retry, which
/// would ask the port again, does not run.
#[tokio::test]
async fn a_conflict_in_the_recording_is_not_retried() -> TestResult {
    for sqlstate in ["40P01", "40001"] {
        let w = World::new(&format!("goal_heads_conflict_{}", sqlstate.to_lowercase())).await?;
        let created = w.create("conflicted").await?;
        let series = created.goal_handle.into_inner();
        *w.log.extra.lock().expect("unpoisoned") =
            vec![(CONFLICTS, object(json!({ "sqlstate": sqlstate })))];
        let calls = w.calls();
        let direct = w
            .transition_direct(created.goal_id, GoalTransitionKind::Start, "start")
            .await;
        let Err(StorageError::Unavailable(message)) = &direct else {
            panic!("{sqlstate}: a store fault, not a retryable conflict: {direct:?}");
        };
        assert!(message.contains(sqlstate), "{message}");
        assert_eq!(w.calls(), calls + 1, "{sqlstate}: asked once, not retried");
        let engine = w
            .transition(created.goal_id, GoalTransitionKind::Start, "start")
            .await
            .expect_err("the conflict fails the write");
        assert_eq!(engine.code, ErrorCode::Internal, "{sqlstate}: {engine:?}");
        assert_eq!(
            w.calls(),
            calls + 2,
            "{sqlstate}: asked once more, not retried"
        );
        assert_eq!(w.head(series).await?, Some(created.goal_id.into_inner()));
        assert_eq!(w.versions(series).await?, 1);
    }
    Ok(())
}

/// The `reason` of each `public.head_reason` row, in insert order.
async fn reasons(w: &World) -> TestResult<Vec<Option<String>>> {
    Ok(
        sqlx::query_scalar("SELECT reason FROM public.head_reason ORDER BY id")
            .fetch_all(w.pg.pool_for_tests())
            .await?,
    )
}

/// A row key PostgreSQL would fold: spliced unquoted, `Reason` names the
/// column `reason`, which `jsonb_populate_record` would leave NULL. It fails
/// the step before any statement; the lowercase key stores its value.
#[tokio::test]
async fn a_recording_key_postgres_would_fold_fails_the_step() -> TestResult {
    let w = World::new("goal_heads_folded_key").await?;
    let created = w.create("folded").await?;
    let series = created.goal_handle.into_inner();
    *w.log.extra.lock().expect("unpoisoned") =
        vec![(REASONS, object(json!({ "Reason": "closed" })))];
    let sequence = w.log_sequence().await?;
    let folded = w
        .transition_direct(created.goal_id, GoalTransitionKind::Start, "start")
        .await;
    assert_eq!(
        reasons(&w).await?,
        Vec::<Option<String>>::new(),
        "no host row"
    );
    let Err(StorageError::Internal(message)) = &folded else {
        panic!("a folded key fails the step: {folded:?}");
    };
    assert!(
        message.contains("Reason") && message.contains(REASONS.as_str()),
        "{message}"
    );
    assert_eq!(w.head(series).await?, Some(created.goal_id.into_inner()));
    assert_eq!(w.versions(series).await?, 1);
    assert_eq!(w.log_sequence().await?, sequence, "no statement ran");

    *w.log.extra.lock().expect("unpoisoned") =
        vec![(REASONS, object(json!({ "reason": "closed" })))];
    let started = w
        .transition_direct(created.goal_id, GoalTransitionKind::Start, "start")
        .await?;
    assert_eq!(w.head(series).await?, Some(started.goal_id.into_inner()));
    assert_eq!(reasons(&w).await?, vec![Some("closed".to_owned())]);
    Ok(())
}

/// A deferred constraint on a recorded table is checked at the step's
/// commit, like any commit-time failure: a duplicate the second move records
/// fails that step with the constraint's own class, rolls back the move and
/// its rows, and leaves the first move's row.
#[tokio::test]
async fn a_deferred_constraint_on_a_recorded_table_fails_at_commit() -> TestResult {
    let w = World::new("goal_heads_deferred_unique").await?;
    let key = Uuid::now_v7();
    *w.log.extra.lock().expect("unpoisoned") = vec![(ONCE, object(json!({ "series": key })))];
    let created = w.create("once").await?;
    let series = created.goal_handle.into_inner();
    let (baseline, calls) = (w.log_baseline().await?, w.calls());
    let duplicate = w
        .transition_direct(created.goal_id, GoalTransitionKind::Start, "start")
        .await;
    let Err(StorageError::ConstraintViolation(message)) = &duplicate else {
        panic!("the commit's constraint fails the step: {duplicate:?}");
    };
    assert!(message.contains("23505"), "{message}");
    assert_eq!(w.calls(), calls + 1);
    assert_eq!(w.head(series).await?, Some(created.goal_id.into_inner()));
    assert_eq!(w.versions(series).await?, 1);
    assert!(
        w.log_since(baseline).await?.is_empty(),
        "the move's rows roll back"
    );
    let kept: Vec<Uuid> = sqlx::query_scalar("SELECT series FROM public.head_once")
        .fetch_all(w.pg.pool_for_tests())
        .await?;
    assert_eq!(kept, vec![key], "the first move's row survives");
    Ok(())
}
