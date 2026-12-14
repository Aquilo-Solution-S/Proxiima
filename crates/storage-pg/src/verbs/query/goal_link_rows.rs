//! The child series, bound work series and dependents of one Goal series.

use proxiima_core::StorageError;
use proxiima_core::verbs::query::GoalLinkRows;
use sqlx::PgConnection;

use crate::error::map_err;

/// Children are the series whose current head names `goal` in `parent_handle`
/// (what `decompose` writes), not the goals that merely depend on it. Work is
/// each series `goal_work_binding` binds to the goal. Dependents are the
/// series whose current head names `goal` as a prerequisite. Follow-ups are
/// the series that follow `goal` up. All are what
/// the session's row policy shows, by series handle; the engine admits them
/// through the ordinary reads, which decide forgotten and unreadable series.
pub(crate) async fn goal_link_rows_on_connection(
    connection: &mut PgConnection,
    goal: uuid::Uuid,
) -> Result<GoalLinkRows, StorageError> {
    let children = sqlx::query_scalar(
        "SELECT c.handle \
           FROM proxiima_core.goal_head h \
           JOIN proxiima_core.goal c ON c.handle = h.handle AND c.t = h.t \
          WHERE c.parent_handle = $1 \
          ORDER BY c.handle",
    )
    .bind(goal)
    .fetch_all(&mut *connection)
    .await
    .map_err(map_err)?;
    let work = sqlx::query_scalar(
        "SELECT memory_handle FROM proxiima_core.goal_work_binding \
          WHERE goal_handle = $1 ORDER BY memory_handle",
    )
    .bind(goal)
    .fetch_all(&mut *connection)
    .await
    .map_err(map_err)?;
    let dependents = sqlx::query_scalar(
        "SELECT d.handle \
           FROM proxiima_core.goal d \
           JOIN proxiima_core.goal_head h ON h.handle = d.handle AND h.t = d.t \
          WHERE d.prerequisite_handles @> ARRAY[$1::uuid] \
          ORDER BY d.handle",
    )
    .bind(goal)
    .fetch_all(&mut *connection)
    .await
    .map_err(map_err)?;
    // `Proxiima.Goals.followRevision`: every version of a follow-up names
    // what its set named, so the head names it whichever version is read.
    let follow_ups = sqlx::query_scalar(
        "SELECT f.handle \
           FROM proxiima_core.goal f \
           JOIN proxiima_core.goal_head h ON h.handle = f.handle AND h.t = f.t \
          WHERE f.follows_handle = $1 \
          ORDER BY f.handle",
    )
    .bind(goal)
    .fetch_all(&mut *connection)
    .await
    .map_err(map_err)?;
    Ok(GoalLinkRows {
        children,
        work,
        dependents,
        follow_ups,
    })
}
