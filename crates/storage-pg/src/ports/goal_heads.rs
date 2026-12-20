//! The host's goal-head port, what it is handed and answers, and the one
//! place storage asks it.

use std::sync::Arc;

use proxiima_core::storage_ports::{
    GoalHeadMove, HostStateParticipantDescriptor, StateSurfaceName,
};
use proxiima_core::{PgIdent, StorageError, StorageRule};
use serde_json::{Map, Value};
use sqlx::{Postgres, Transaction};

/// One head-moving step's moves, as storage hands them to the host's
/// [`PgGoalHeadPort`] (`Proxiima.Goals.headPortCalled`,
/// `Proxiima.Goals.headPortEnd`). Storage builds it; a port only borrows it,
/// so nothing outside storage can ask a port about a step storage did not
/// make.
///
/// A port reads it:
///
/// ```
/// use proxiima_storage_pg::GoalHeadStep;
///
/// fn read(step: &GoalHeadStep) -> usize {
///     step.moves().len()
/// }
/// ```
///
/// and cannot build one:
///
/// ```compile_fail,E0451
/// let _ = proxiima_storage_pg::GoalHeadStep { moves: Vec::new() };
/// ```
#[derive(Debug)]
pub struct GoalHeadStep {
    moves: Vec<GoalHeadMove>,
}

impl GoalHeadStep {
    /// `None` when nothing moved. Sorted by (owner, series).
    fn new(mut moves: Vec<GoalHeadMove>) -> Option<Self> {
        if moves.is_empty() {
            return None;
        }
        moves.sort_by_key(|head| (head.owner, head.series.into_inner()));
        Some(Self { moves })
    }

    /// Never empty; at most one move per series; ascending (owner, series).
    /// Moves of one series commit in a chain: each names as prior the head
    /// the one before it left, so a host orders each against its own log by
    /// comparing that prior with the head it keeps.
    #[must_use]
    pub fn moves(&self) -> &[GoalHeadMove] {
        &self.moves
    }

    /// Refuse this step. The only way to make a [`GoalHeadRefusal`].
    /// `reason` is shown to the step's caller: no row value, no database
    /// text.
    #[must_use]
    pub fn refuse(&self, reason: impl Into<String>) -> GoalHeadRefusal {
        GoalHeadRefusal {
            reason: reason.into(),
        }
    }
}

/// A host's refusal of one head-moving step, made only from that step
/// ([`GoalHeadStep::refuse`]). The step rolls back and its caller is refused
/// with the reason (`Proxiima.Goals.headRefusalAnswer`).
///
/// A port refuses through the step:
///
/// ```
/// use proxiima_storage_pg::{GoalHeadRecording, GoalHeadRefusal, GoalHeadStep, PgGoalHeadPort};
///
/// struct Declines;
///
/// impl PgGoalHeadPort for Declines {
///     fn goal_heads_moved(
///         &self,
///         step: &GoalHeadStep,
///     ) -> Result<GoalHeadRecording, GoalHeadRefusal> {
///         Err(step.refuse("declined"))
///     }
/// }
/// ```
///
/// and cannot build a refusal without one:
///
/// ```compile_fail,E0451
/// let _ = proxiima_storage_pg::GoalHeadRefusal { reason: String::new() };
/// ```
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("{reason}")]
pub struct GoalHeadRefusal {
    reason: String,
}

impl GoalHeadRefusal {
    /// The sentence the step's caller reads.
    #[must_use]
    pub fn reason(&self) -> &str {
        &self.reason
    }
}

/// The inserts a port asks the engine to run for a step it accepts, in
/// order. Storage runs them itself, on the transaction that moves the head
/// (`Proxiima.Goals.headRecordingRuns`), so they commit with the move or not
/// at all.
#[derive(Debug, Default)]
pub struct GoalHeadRecording {
    rows: Vec<(StateSurfaceName, Map<String, Value>)>,
}

impl GoalHeadRecording {
    /// A recording with no row: the port accepts the step and asks for
    /// nothing.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// One insert into `table`, which the participant declares
    /// ([`crate::PgHostStateParticipant::declared_tables`]); a row for any
    /// other table fails the step. Keys are column names in the lowercase
    /// spelling an unquoted identifier names; a key with an uppercase letter
    /// fails the step before any statement. A column the row
    /// leaves out takes its default; a key with JSON `null` inserts NULL.
    /// The table's triggers and row policies run as for any insert, under
    /// the step's role. Whether the table keeps the row is its own business:
    /// a request table whose trigger performs the write and stores nothing
    /// accepts the step. An insert the database refuses or fails, a
    /// constraint, a trigger's exception or a deadlock alike, fails the step
    /// as [`StorageError::Unavailable`] naming only its SQLSTATE: it is not
    /// retried and does not read as the caller's input or as a refusal. A
    /// deferred constraint on a recorded table is checked at the step's
    /// commit and answered like any commit-time failure, not as
    /// `Unavailable`.
    pub fn row(&mut self, table: StateSurfaceName, row: Map<String, Value>) -> &mut Self {
        self.rows.push((table, row));
        self
    }

    /// Run the inserts on `tx`, the step's transaction
    /// (`Proxiima.Goals.head_recording_stays_on_the_step`): what they wrote
    /// is durable exactly when the head move is
    /// (`Proxiima.Goals.head_recording_shares_the_moves_fate`). A table
    /// outside `declared` or a bad identifier fails before the first
    /// statement as `Internal`; a statement the database refuses or fails is
    /// `Unavailable` with its SQLSTATE alone
    /// ([`crate::error::goal_head_store_fault`]), so it is neither retried
    /// nor read as the caller's input or as the host's refusal.
    async fn store(
        self,
        tx: &mut Transaction<'_, Postgres>,
        declared: &'static [StateSurfaceName],
    ) -> Result<(), StorageError> {
        struct Planned {
            table: StateSurfaceName,
            ident: PgIdent,
            columns: Vec<PgIdent>,
            row: Map<String, Value>,
        }
        let mut planned = Vec::with_capacity(self.rows.len());
        for (table, row) in self.rows {
            if !declared.contains(&table) {
                return Err(StorageError::Internal(format!(
                    "goal-head recording names {}, which the participant does not declare",
                    table.as_str()
                )));
            }
            // A key is spliced unquoted, so PostgreSQL folds it to lowercase,
            // while `jsonb_populate_record` matches keys exactly: any other
            // spelling would store NULL in the column it names.
            if let Some(key) = row
                .keys()
                .find(|key| key.bytes().any(|byte| byte.is_ascii_uppercase()))
            {
                return Err(StorageError::Internal(format!(
                    "goal-head recording names the column {key} of {}, which is not the \
                     lowercase spelling its unquoted identifier names",
                    table.as_str()
                )));
            }
            let mut columns = row
                .keys()
                .map(|key| PgIdent::column(key))
                .collect::<Result<Vec<_>, _>>()?;
            columns.sort_by(|left, right| left.as_str().cmp(right.as_str()));
            planned.push(Planned {
                table,
                ident: PgIdent::table(table.as_str())?,
                columns,
                row,
            });
        }
        // A run is a maximal sequence of rows with one table and one key
        // set, so a key a row leaves out takes its default rather than the
        // NULL a wider column list would give it.
        let mut planned = planned.into_iter().peekable();
        while let Some(Planned {
            table,
            ident,
            columns,
            row,
        }) = planned.next()
        {
            let mut run = vec![row];
            while let Some(next) =
                planned.next_if(|next| next.table == table && next.columns == columns)
            {
                run.push(next.row);
            }
            if columns.is_empty() {
                for _ in &run {
                    crate::json_rows::insert_defaults(tx.as_mut(), &ident)
                        .await
                        .map_err(crate::error::goal_head_store_fault)?;
                }
            } else {
                crate::json_rows::insert(tx.as_mut(), &ident, &columns, &run)
                    .await
                    .map_err(crate::error::goal_head_store_fault)?;
            }
        }
        Ok(())
    }
}

/// Registered on the host's [`crate::PgHostStateParticipant`] to record
/// where a Goal series' current head moves (`Proxiima.Goals.headPortCalled`).
///
/// Storage asks it after the head row is written and every guard of the
/// step has passed, before the commit; never for an idempotent replay or a
/// refused step (`Proxiima.Goals.HeadStep`). It reads the step and answers
/// with a value: the rows storage inserts for it on the step's transaction,
/// or a refusal. It is handed no connection and no transaction, and it must
/// have no effect of its own, since a step retried after a deadlock asks it
/// again. A host that decides from its own state does so in the database,
/// in a constraint or trigger on the table it records into; a row the
/// database refuses there, by any SQLSTATE, fails the step as
/// [`StorageError::Unavailable`] naming the SQLSTATE alone, which is neither
/// retried nor read as the caller's input. A deferred constraint on a
/// recorded table is checked at the step's commit and answered like any
/// commit-time failure, not as `Unavailable`. Only [`GoalHeadStep::refuse`]
/// refuses the step by name.
///
/// A port is asked only with a step storage made:
///
/// ```
/// use proxiima_storage_pg::{GoalHeadStep, PgGoalHeadPort};
///
/// fn call(port: &dyn PgGoalHeadPort, step: &GoalHeadStep) {
///     let _ = port.goal_heads_moved(step);
/// }
/// ```
///
/// never with moves its caller holds:
///
/// ```compile_fail,E0308
/// use proxiima_core::storage_ports::GoalHeadMove;
/// use proxiima_storage_pg::PgGoalHeadPort;
///
/// fn call(port: &dyn PgGoalHeadPort, moves: &[GoalHeadMove]) {
///     let _ = port.goal_heads_moved(moves);
/// }
/// ```
pub trait PgGoalHeadPort: Send + Sync {
    /// Answer `step`, which moved at least one head.
    ///
    /// # Errors
    ///
    /// A [`GoalHeadRefusal`] rolls back the step that moved the heads; its
    /// caller is refused with the reason
    /// (`Proxiima.Goals.headRefusalAnswer`).
    fn goal_heads_moved(&self, step: &GoalHeadStep) -> Result<GoalHeadRecording, GoalHeadRefusal>;
}

/// The goal-head port captured at registration with the participant's
/// declared tables, or none: the steps that move heads carry this, and do
/// no extra read when it is empty. Opaque outside storage; a host passes it
/// from its store to its migration registry
/// ([`crate::PgSidecarRegistryFrozen::with_goal_heads`]).
#[derive(Clone, Default)]
pub struct PgGoalHeadRegistration(Option<Registered>);

#[derive(Clone)]
struct Registered {
    port: Arc<dyn PgGoalHeadPort>,
    descriptor: HostStateParticipantDescriptor,
}

impl std::fmt::Debug for PgGoalHeadRegistration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("PgGoalHeadRegistration")
            .field(&self.0.is_some())
            .finish()
    }
}

impl PgGoalHeadRegistration {
    /// The port with the descriptor captured at the same registration.
    pub(crate) fn capture(
        port: Option<Arc<dyn PgGoalHeadPort>>,
        descriptor: HostStateParticipantDescriptor,
    ) -> Self {
        Self(port.map(|port| Registered { port, descriptor }))
    }

    pub(crate) const fn is_registered(&self) -> bool {
        self.0.is_some()
    }

    /// Note the current heads of `series` before an evolution moves them;
    /// a series already noted keeps its first prior. Nothing without a port
    /// or a series.
    pub(crate) async fn note_evolution_priors(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        series: &[uuid::Uuid],
    ) -> Result<(), StorageError> {
        if !self.is_registered() || series.is_empty() {
            return Ok(());
        }
        sqlx::query(EVOLUTION_PRIORS)
            .execute(&mut **tx)
            .await
            .map_err(crate::error::map_err)?;
        sqlx::query(
            "INSERT INTO pg_temp.goal_head_evolution_prior (handle, owner_id, t, state)
             SELECT k.handle, h.owner_id, h.t, g.state
               FROM unnest($1::uuid[]) AS k(handle)
               LEFT JOIN proxiima_core.goal_head h ON h.handle = k.handle
               LEFT JOIN proxiima_core.goal g ON g.t = h.t
             ON CONFLICT (handle) DO NOTHING",
        )
        .bind(series)
        .execute(&mut **tx)
        .await
        .map_err(crate::error::map_err)?;
        Ok(())
    }

    /// Ask the port about `moves` and run what it answers on `tx`; nothing
    /// when no port is registered or nothing moved. A refusal is
    /// [`StorageRule::GoalHeadRefused`] with the host's reason, and the
    /// caller's step ends refused; inserts storage could not run fail it as
    /// `Unavailable`, and a later failure of the step with that failure
    /// (`Proxiima.Goals.headPortEnd` over `Proxiima.Goals.HeadPortAnswer`,
    /// ending in a `Proxiima.Goals.HeadStepEnd` that commits per
    /// `Proxiima.Goals.HeadStepEnd.commits`). Only a recorded answer commits
    /// (`Proxiima.Goals.a_head_step_commits_only_recorded`), and only a
    /// refusal ends refused (`Proxiima.Goals.only_a_head_refusal_ends_refused`).
    pub(crate) async fn record(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        moves: Vec<GoalHeadMove>,
    ) -> Result<(), StorageError> {
        let Some(registered) = &self.0 else {
            return Ok(());
        };
        let Some(step) = GoalHeadStep::new(moves) else {
            return Ok(());
        };
        let recording =
            registered
                .port
                .goal_heads_moved(&step)
                .map_err(|refusal| StorageError::Refused {
                    rule: StorageRule::GoalHeadRefused,
                    detail: refusal.reason,
                })?;
        recording.store(tx, registered.descriptor.tables()).await
    }
}

/// A schema evolution's note of the heads it is about to move, kept on its
/// own transaction: the first head seen for a series is its prior, and a
/// series with no head then is noted as absent.
const EVOLUTION_PRIORS: &str = "CREATE TEMP TABLE IF NOT EXISTS goal_head_evolution_prior (
        handle uuid PRIMARY KEY,
        owner_id uuid,
        t uuid,
        state proxiima_core.goal_state
    ) ON COMMIT DROP";

/// A noted series, its owner, version and state; all but the series are
/// absent for a series that had no head.
type NotedPrior = (
    uuid::Uuid,
    Option<uuid::Uuid>,
    Option<uuid::Uuid>,
    Option<proxiima_core::verbs::goal_write::GoalState>,
);

/// The moves of every head the evolution noted, from its noted prior to
/// the head it leaves; none when it noted nothing.
pub(crate) async fn evolution_moves(
    tx: &mut Transaction<'_, Postgres>,
) -> Result<Vec<GoalHeadMove>, StorageError> {
    let noted: bool =
        sqlx::query_scalar("SELECT to_regclass('pg_temp.goal_head_evolution_prior') IS NOT NULL")
            .fetch_one(&mut **tx)
            .await
            .map_err(crate::error::map_err)?;
    if !noted {
        return Ok(Vec::new());
    }
    let noted: Vec<NotedPrior> =
        sqlx::query_as("SELECT handle, owner_id, t, state FROM pg_temp.goal_head_evolution_prior")
            .fetch_all(&mut **tx)
            .await
            .map_err(crate::error::map_err)?;
    let mut series = Vec::with_capacity(noted.len());
    let mut before = std::collections::BTreeMap::new();
    for (handle, owner, t, state) in noted {
        series.push(handle);
        if let (Some(owner), Some(t), Some(state)) = (owner, t, state) {
            before.insert(
                handle,
                (
                    proxiima_core::OwnerId::new(owner),
                    proxiima_core::storage_ports::GoalHeadVersion {
                        goal: proxiima_core::GoalId::new(t),
                        state,
                    },
                ),
            );
        }
    }
    let after = GoalHeadSnapshot::read(tx.as_mut(), &series).await?;
    GoalHeadSnapshot(before).moves_to(
        &after,
        proxiima_core::storage_ports::GoalHeadCause::Evolution,
    )
}

/// The current heads of some Goal series, read on the step's transaction:
/// the side of a move a step that rewrites many series at once compares.
#[derive(Debug, Default)]
pub(crate) struct GoalHeadSnapshot(
    std::collections::BTreeMap<
        uuid::Uuid,
        (
            proxiima_core::OwnerId,
            proxiima_core::storage_ports::GoalHeadVersion,
        ),
    >,
);

impl GoalHeadSnapshot {
    /// The heads of `series` as the transaction sees them; a series with no
    /// head is absent.
    pub(crate) async fn read(
        conn: &mut sqlx::PgConnection,
        series: &[uuid::Uuid],
    ) -> Result<Self, StorageError> {
        let rows: Vec<(
            uuid::Uuid,
            uuid::Uuid,
            uuid::Uuid,
            proxiima_core::verbs::goal_write::GoalState,
        )> = sqlx::query_as(
            "SELECT h.handle, h.owner_id, h.t, g.state
                   FROM proxiima_core.goal_head h
                   JOIN proxiima_core.goal g ON g.t = h.t
                  WHERE h.handle = ANY($1::uuid[])",
        )
        .bind(series)
        .fetch_all(conn)
        .await
        .map_err(crate::error::map_err)?;
        Ok(Self(
            rows.into_iter()
                .map(|(handle, owner, t, state)| {
                    (
                        handle,
                        (
                            proxiima_core::OwnerId::new(owner),
                            proxiima_core::storage_ports::GoalHeadVersion {
                                goal: proxiima_core::GoalId::new(t),
                                state,
                            },
                        ),
                    )
                })
                .collect(),
        ))
    }

    /// The heads of every Goal series of `owner`.
    pub(crate) async fn read_owner(
        conn: &mut sqlx::PgConnection,
        owner: proxiima_core::OwnerId,
    ) -> Result<Self, StorageError> {
        let series: Vec<uuid::Uuid> =
            sqlx::query_scalar("SELECT handle FROM proxiima_core.goal_head WHERE owner_id = $1")
                .bind(owner.into_inner())
                .fetch_all(&mut *conn)
                .await
                .map_err(crate::error::map_err)?;
        Self::read(conn, &series).await
    }

    /// The series this snapshot holds a head for.
    pub(crate) fn series(&self) -> Vec<uuid::Uuid> {
        self.0.keys().copied().collect()
    }

    /// One move of `cause` for each series whose head differs between
    /// `self` (before) and `after`.
    ///
    /// # Errors
    ///
    /// `Internal` for a move the ledger refuses for `cause`
    /// (`Proxiima.Goals.headMoveShape`) or a series that changed owner.
    pub(crate) fn moves_to(
        &self,
        after: &Self,
        cause: proxiima_core::storage_ports::GoalHeadCause,
    ) -> Result<Vec<GoalHeadMove>, StorageError> {
        let series: std::collections::BTreeSet<_> =
            self.0.keys().chain(after.0.keys()).copied().collect();
        let mut moves = Vec::new();
        for handle in series {
            let prior = self.0.get(&handle);
            let current = after.0.get(&handle);
            if prior.map(|(_, version)| version) == current.map(|(_, version)| version) {
                continue;
            }
            let owner = match (prior, current) {
                (Some((before, _)), Some((now, _))) if before != now => {
                    return Err(StorageError::Internal(
                        "a Goal series changed owner while its head moved".into(),
                    ));
                }
                (Some((owner, _)), _) | (None, Some((owner, _))) => *owner,
                (None, None) => continue,
            };
            moves.push(
                GoalHeadMove::new(
                    owner,
                    proxiima_core::goal_collaboration::GoalHandle::new(handle),
                    prior.map(|(_, version)| *version),
                    current.map(|(_, version)| *version),
                    cause,
                )
                .map_err(|error| StorageError::Internal(error.to_string()))?,
            );
        }
        Ok(moves)
    }
}
