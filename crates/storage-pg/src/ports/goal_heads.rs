//! The host's goal-head port and the one place storage calls it.

use std::sync::Arc;

use proxiima_core::StorageError;
use proxiima_core::storage_ports::GoalHeadMove;
use sqlx::{Postgres, Transaction};

/// Registered on the host's [`crate::PgHostStateParticipant`] to record
/// where a Goal series' current head moves, on the transaction that moves it
/// (`Proxiima.Goals.headPortCalled`).
///
/// Storage calls it after the head row is written and every guard of the
/// step has passed, before the commit; never for an idempotent replay or a
/// refused step (`Proxiima.Goals.HeadStep`). `Err` rolls back the move and
/// everything the callback wrote. Per call, at most one move per series, in ascending
/// (owner, series) order. Moves of one series commit in a chain: each names
/// as prior the head the one before it left, so a host orders each against
/// its own log by comparing that prior with the head it keeps.
///
/// As with [`crate::PgHostStateLifecyclePort`], the callback runs
/// transaction-local SQL on the host's declared tables only, on the role
/// and fences the step already holds; it must not perform external effects
/// or wait for external operations. A Goal write holds the series' head row
/// until it commits, so a slow callback stalls that series' writers.
#[async_trait::async_trait]
pub trait PgGoalHeadPort: Send + Sync {
    /// Record `moves`, which is never empty.
    ///
    /// # Errors
    ///
    /// Any error rolls back the step that moved the heads.
    async fn goal_heads_moved(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        moves: &[GoalHeadMove],
    ) -> Result<(), StorageError>;
}

/// The goal-head port captured at registration, or none: the steps that
/// move heads carry this, and do no extra read when it is empty.
#[derive(Clone, Default)]
pub(crate) struct GoalHeadPort(Option<Arc<dyn PgGoalHeadPort>>);

impl std::fmt::Debug for GoalHeadPort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("GoalHeadPort")
            .field(&self.0.is_some())
            .finish()
    }
}

impl GoalHeadPort {
    pub(crate) fn new(port: Option<Arc<dyn PgGoalHeadPort>>) -> Self {
        Self(port)
    }

    pub(crate) fn port(&self) -> Option<Arc<dyn PgGoalHeadPort>> {
        self.0.clone()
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

    /// Hand `moves` to the port, sorted by (owner, series); nothing when no
    /// port is registered or nothing moved.
    pub(crate) async fn record(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        mut moves: Vec<GoalHeadMove>,
    ) -> Result<(), StorageError> {
        let Some(port) = &self.0 else {
            return Ok(());
        };
        if moves.is_empty() {
            return Ok(());
        }
        moves.sort_by_key(|head| (head.owner, head.series.into_inner()));
        port.goal_heads_moved(tx, &moves).await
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
