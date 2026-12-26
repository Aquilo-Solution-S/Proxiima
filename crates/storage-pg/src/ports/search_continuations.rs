//! Search continuation plans in `proxiima_core.search_continuation_plans`,
//! read and written on the platform scope: every replica of the store reads
//! the plans any replica stored.

use std::time::Duration;

use proxiima_core::{SearchContinuationPlan, SearchContinuationPort, SqlText, StorageError};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::PgStorage;
use crate::error::map_err;
use crate::owner_scope::finish_transaction;

/// How long the store keeps a plan and how many plans and bytes it keeps.
#[derive(Debug, Clone, Copy)]
struct PlanBounds {
    ttl: Duration,
    max_entries: i64,
    max_bytes: i64,
}

const BOUNDS: PlanBounds = PlanBounds {
    ttl: Duration::from_secs(proxiima_core::ledger!(
        Proxiima.Search.continuationPlanTtlSeconds
    )),
    max_entries: proxiima_core::ledger!(Proxiima.Search.continuationPlanMaxEntries),
    max_bytes: proxiima_core::ledger!(Proxiima.Search.continuationPlanMaxBytes),
};

// Every statement reads the clock as it runs (`clock_timestamp()`), after
// any lock it waited for, so a transaction that waited never measures a plan
// against the time it began.

/// Delete every plan past its time to live: the store's own expiry, run
/// wherever a plan is stored or looked up.
const DELETE_EXPIRED_SQL: &str =
    "DELETE FROM proxiima_core.search_continuation_plans WHERE expires_at <= clock_timestamp()";

async fn delete_expired(conn: &mut PgConnection) -> Result<(), StorageError> {
    sqlx::query(DELETE_EXPIRED_SQL)
        .execute(&mut *conn)
        .await
        .map_err(map_err)?;
    Ok(())
}

/// Keep `plan`, after deleting the expired plans, then delete the least
/// recently used other plans until the store is within `bounds` again. A plan
/// larger than the byte bound by itself is refused, and nothing is deleted.
async fn store(
    conn: &mut PgConnection,
    plan_id: Uuid,
    plan: &SearchContinuationPlan,
    bounds: PlanBounds,
) -> Result<(), StorageError> {
    // Stores take turns, so concurrent stores on any replica cannot both
    // count a plan the other evicts. One message, since every other search
    // that stores a plan waits while this transaction makes round trips.
    let mut lock = SqlText::new(
        "LOCK TABLE proxiima_core.search_continuation_plans IN SHARE ROW EXCLUSIVE MODE; ",
    );
    lock.push(DELETE_EXPIRED_SQL);
    sqlx::raw_sql(lock)
        .execute(&mut *conn)
        .await
        .map_err(map_err)?;
    let plan_bytes: i32 = sqlx::query_scalar(
        "INSERT INTO proxiima_core.search_continuation_plans
             (plan_id, base_fingerprint, fingerprint, body, expires_at)
         VALUES ($1, $2, $3, $4, clock_timestamp() + make_interval(secs => $5))
         RETURNING plan_bytes",
    )
    .bind(plan_id)
    .bind(&plan.base_fingerprint)
    .bind(&plan.fingerprint)
    .bind(&plan.body)
    .bind(bounds.ttl.as_secs_f64())
    .fetch_one(&mut *conn)
    .await
    .map_err(map_err)?;
    if i64::from(plan_bytes) > bounds.max_bytes {
        return Err(StorageError::Internal(format!(
            "a search continuation plan of {plan_bytes} bytes exceeds the store's bound of {} bytes",
            bounds.max_bytes
        )));
    }
    // A continuation moves a plan's expiry on by the same time to live, so
    // the latest expiry is the most recently used plan.
    sqlx::query(
        "DELETE FROM proxiima_core.search_continuation_plans AS plan
          USING (SELECT plan_id,
                        row_number() OVER newest AS place,
                        sum(plan_bytes) OVER newest AS bytes
                   FROM proxiima_core.search_continuation_plans
                  WHERE plan_id <> $1
                 WINDOW newest AS (ORDER BY expires_at DESC, plan_id DESC
                                   ROWS UNBOUNDED PRECEDING)) AS kept
          WHERE plan.plan_id = kept.plan_id
            AND (kept.place >= $2 OR kept.bytes + $3 > $4)",
    )
    .bind(plan_id)
    .bind(bounds.max_entries)
    .bind(i64::from(plan_bytes))
    .bind(bounds.max_bytes)
    .execute(&mut *conn)
    .await
    .map_err(map_err)?;
    Ok(())
}

async fn peek(
    conn: &mut PgConnection,
    plan_id: Uuid,
) -> Result<Option<SearchContinuationPlan>, StorageError> {
    delete_expired(conn).await?;
    let row: Option<(String, String, Vec<u8>)> = sqlx::query_as(
        "SELECT base_fingerprint, fingerprint, body
           FROM proxiima_core.search_continuation_plans
          WHERE plan_id = $1 AND expires_at > clock_timestamp()",
    )
    .bind(plan_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(map_err)?;
    Ok(row.map(
        |(base_fingerprint, fingerprint, body)| SearchContinuationPlan {
            base_fingerprint,
            fingerprint,
            body,
        },
    ))
}

async fn continue_plan(
    conn: &mut PgConnection,
    plan_id: Uuid,
    fingerprint: &str,
    bounds: PlanBounds,
) -> Result<bool, StorageError> {
    delete_expired(conn).await?;
    let extended = sqlx::query(
        "UPDATE proxiima_core.search_continuation_plans
            SET expires_at = greatest(expires_at, clock_timestamp() + make_interval(secs => $3))
          WHERE plan_id = $1 AND fingerprint = $2 AND expires_at > clock_timestamp()",
    )
    .bind(plan_id)
    .bind(fingerprint)
    .bind(bounds.ttl.as_secs_f64())
    .execute(&mut *conn)
    .await
    .map_err(map_err)?;
    Ok(extended.rows_affected() == 1)
}

#[async_trait::async_trait]
impl SearchContinuationPort for PgStorage {
    async fn store_search_continuation(
        &self,
        plan_id: Uuid,
        plan: &SearchContinuationPlan,
    ) -> Result<(), StorageError> {
        let mut tx = self.platform_transaction().await?;
        let result = store(&mut tx, plan_id, plan, BOUNDS).await;
        finish_transaction(tx, result).await
    }

    async fn peek_search_continuation(
        &self,
        plan_id: Uuid,
    ) -> Result<Option<SearchContinuationPlan>, StorageError> {
        let mut tx = self.platform_transaction().await?;
        let result = peek(&mut tx, plan_id).await;
        finish_transaction(tx, result).await
    }

    async fn continue_search_continuation(
        &self,
        plan_id: Uuid,
        fingerprint: &str,
    ) -> Result<bool, StorageError> {
        let mut tx = self.platform_transaction().await?;
        let result = continue_plan(&mut tx, plan_id, fingerprint, BOUNDS).await;
        finish_transaction(tx, result).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixtures::fresh_pg;

    fn plan(fingerprint: &str, body_bytes: usize) -> SearchContinuationPlan {
        SearchContinuationPlan {
            base_fingerprint: format!("base-{fingerprint}"),
            fingerprint: fingerprint.to_owned(),
            body: vec![7; body_bytes],
        }
    }

    /// Store `plan` under a fresh handle with `bounds`, in its own
    /// transaction, committed only when the store kept it.
    async fn try_store(
        pg: &PgStorage,
        plan: &SearchContinuationPlan,
        bounds: PlanBounds,
    ) -> Result<Uuid, StorageError> {
        let plan_id = Uuid::new_v4();
        let mut tx = pg.platform_transaction().await.expect("platform");
        let result = store(&mut tx, plan_id, plan, bounds).await;
        finish_transaction(tx, result).await.map(|()| plan_id)
    }

    async fn stored(pg: &PgStorage, plan: &SearchContinuationPlan, bounds: PlanBounds) -> Uuid {
        try_store(pg, plan, bounds).await.expect("store")
    }

    async fn plan_ids(pg: &PgStorage) -> Vec<Uuid> {
        let mut tx = pg.platform_transaction().await.expect("platform");
        let mut ids: Vec<Uuid> =
            sqlx::query_scalar("SELECT plan_id FROM proxiima_core.search_continuation_plans")
                .fetch_all(&mut *tx)
                .await
                .expect("plan ids");
        ids.sort();
        ids
    }

    fn sorted(mut ids: Vec<Uuid>) -> Vec<Uuid> {
        ids.sort();
        ids
    }

    const BOUNDS_FOR_TESTS: PlanBounds = PlanBounds {
        ttl: BOUNDS.ttl,
        max_entries: 2,
        max_bytes: 1_000,
    };

    /// `plan(_, body)` takes 13 bytes more than its body: its fingerprints.
    #[tokio::test]
    async fn a_store_keeps_the_most_recently_used_plans_within_its_bounds() {
        let (pg, _guard) = fresh_pg("search_plans_bounds").await;
        let bounds = BOUNDS_FOR_TESTS;

        let first = stored(&pg, &plan("fp-1", 10), bounds).await;
        let second = stored(&pg, &plan("fp-2", 10), bounds).await;
        // The wrong fingerprint extends nothing; the right one makes `first`
        // the most recently used plan.
        assert!(
            !pg.continue_search_continuation(first, "fp-2")
                .await
                .expect("continue")
        );
        assert!(
            pg.continue_search_continuation(first, "fp-1")
                .await
                .expect("continue")
        );
        let third = stored(&pg, &plan("fp-3", 10), bounds).await;
        assert_eq!(
            plan_ids(&pg).await,
            sorted(vec![first, third]),
            "the entry bound drops `second`"
        );
        assert_eq!(
            pg.peek_search_continuation(second).await.expect("peek"),
            None
        );

        // 983 bytes leave room for no 23-byte plan under 1,000.
        let large = stored(&pg, &plan("fp-4", 970), bounds).await;
        assert_eq!(
            plan_ids(&pg).await,
            vec![large],
            "the byte bound drops the rest"
        );
        assert_eq!(
            pg.peek_search_continuation(large).await.expect("peek"),
            Some(plan("fp-4", 970))
        );

        // 1,003 bytes alone exceed the bound: refused, and nothing evicted.
        assert!(try_store(&pg, &plan("fp-5", 990), bounds).await.is_err());
        assert_eq!(plan_ids(&pg).await, vec![large]);
    }

    #[tokio::test]
    async fn a_store_deletes_a_plan_past_its_time_to_live() {
        let (pg, _guard) = fresh_pg("search_plans_expiry").await;
        let expiring = PlanBounds {
            ttl: Duration::ZERO,
            ..BOUNDS_FOR_TESTS
        };

        // A lookup deletes it.
        let looked_up = stored(&pg, &plan("fp-1", 10), expiring).await;
        assert_eq!(
            pg.peek_search_continuation(looked_up).await.expect("peek"),
            None
        );
        assert_eq!(plan_ids(&pg).await, Vec::<Uuid>::new());

        // So does a continuation that finds it expired.
        let continued = stored(&pg, &plan("fp-4", 10), expiring).await;
        assert!(
            !pg.continue_search_continuation(continued, "fp-4")
                .await
                .expect("continue")
        );
        assert_eq!(plan_ids(&pg).await, Vec::<Uuid>::new());

        // So does storing another plan.
        stored(&pg, &plan("fp-2", 10), expiring).await;
        let kept = stored(&pg, &plan("fp-3", 10), BOUNDS_FOR_TESTS).await;
        assert_eq!(plan_ids(&pg).await, vec![kept]);
    }
}
