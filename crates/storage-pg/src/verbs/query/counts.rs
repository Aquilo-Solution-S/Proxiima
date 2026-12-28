//! Current-memory counts for `proxiima://memories/counts`.

use proxiima_core::read_models::MemoryCounts;
use proxiima_core::{EntityKind, OwnerId, StorageError};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::error::map_err;
use crate::pg_enums::PgMemoryKind;
use crate::sidecars::int_to_u64;

/// The current memories of `$1`'s owners per kind, those a Goal shows included.
///
/// Each read of `live_memory` names the owners too, though a head shares its
/// memory's owner and a hand-over moves both together: joined by `t` alone, a
/// plan that reads the whole table asks the Goal route, through the row
/// policy, about each row of an owner outside `$1`.
const LIVE_HEADS_SQL: &str = "WITH goal_visible AS MATERIALIZED (
         SELECT DISTINCT ON (memory_handle) memory_t, memory_handle, owner_id
           FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($1::uuid[])
          ORDER BY memory_handle, memory_t DESC
     ), candidates AS (
         SELECT h.handle, h.t, h.kind
           FROM proxiima_core.memory_head h
           JOIN proxiima_core.live_memory m ON m.t = h.t AND m.owner_id = ANY($1::uuid[])
          WHERE h.owner_id = ANY($1::uuid[])
         UNION ALL
         SELECT v.memory_handle, v.memory_t, m.kind
           FROM goal_visible v
           JOIN proxiima_core.live_memory m ON m.t = v.memory_t AND m.owner_id = ANY($1::uuid[])
     ), latest AS (
         SELECT DISTINCT ON (handle) handle, kind
           FROM candidates
          ORDER BY handle, t DESC
     )
     SELECT kind, count(*)::bigint FROM latest GROUP BY kind";

/// The count of current memories, binding `$1`, the owners.
#[cfg(any(test, feature = "testkit"))]
#[doc(hidden)]
#[must_use]
pub fn live_heads_count_sql_for_tests() -> proxiima_core::SqlText {
    proxiima_core::SqlText::new(LIVE_HEADS_SQL)
}

/// Count one live readable head per Memory series. Joining live Memory omits all-forgotten series.
///
/// `read_owners` is the one owner predicate. The per-kind narrowing is the
/// owner RLS on `memory_head` and `goal_head` under the caller's bound scope;
/// no second per-kind filter is added here.
pub(crate) async fn count_memories_on_connection(
    connection: &mut PgConnection,
    read_owners: &[OwnerId],
) -> Result<MemoryCounts, StorageError> {
    let owner_ids: Vec<Uuid> = read_owners
        .iter()
        .copied()
        .map(OwnerId::into_inner)
        .collect();
    let mut counts = MemoryCounts::default();

    let heads: Vec<(PgMemoryKind, i64)> = sqlx::query_as(LIVE_HEADS_SQL)
        .bind(&owner_ids)
        .fetch_all(&mut *connection)
        .await
        .map_err(map_err)?;
    for (kind, count) in heads {
        *counts.slot(EntityKind::from(kind)) += int_to_u64(count, "row count")?;
    }

    // A Goal counts once per series in any state.
    let goals: i64 = sqlx::query_scalar(
        "WITH candidates AS (
             SELECT handle FROM proxiima_core.goal_head
              WHERE owner_id = ANY($1::uuid[])
             UNION
             SELECT h.handle
               FROM proxiima_core.goal_head h
               JOIN proxiima_core.goal_grants_held() a
                 ON a.goal_handle = h.handle
                AND a.controller_generation = h.authority_generation
              WHERE h.owner_id=ANY($1::uuid[]) AND a.reads_goal
         ) SELECT count(*)::bigint FROM candidates",
    )
    .bind(&owner_ids)
    .fetch_one(&mut *connection)
    .await
    .map_err(map_err)?;
    *counts.slot(EntityKind::Goal) += int_to_u64(goals, "goal count")?;
    Ok(counts)
}
