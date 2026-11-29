//! The child series and bound work series of one Goal series.

use proxiima_core::StorageError;
use proxiima_core::verbs::query::GoalLinkRows;
use sqlx::PgConnection;

use crate::error::map_err;

/// Children are the series whose current head names `goal` in `parent_handle`
/// (what `decompose` writes), not the goals that merely depend on it. Work is
/// each series `goal_work_binding` binds to the goal. Both are what the
/// session's row policy shows, by series handle; the engine admits them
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
    Ok(GoalLinkRows { children, work })
}
