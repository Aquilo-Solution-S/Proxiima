//! A failed object purge gives way to the rest of the queue (#482).
//!
//! Each failed delete records its attempt and backs the debt off, and the
//! drain selects only debts that are due, so keys that keep failing never
//! hold back the keys behind them. In-process stores; no object store needed.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use proxiima_core::{
    ColdObjectStore, ObjectCallDeadline, ObjectStoreId, PurgeDeleted, StorageError, UserId,
};
use proxiima_pg_testkit::{db_url, drop_db};
use proxiima_storage_pg::test_fixtures::{create_core_db, create_user};
use proxiima_storage_pg::{ColdPurgeRetryOptions, ColdPurgeRetryOutcome, PgStorage};
use sqlx::PgPool;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const STORE: &str = "s3:aws/backoff";

/// Holds `objects`; refuses every key in `failing` while `refusing` is set.
struct FlakyStore {
    id: ObjectStoreId,
    objects: Mutex<BTreeSet<String>>,
    failing: BTreeSet<String>,
    refusing: AtomicBool,
}

impl FlakyStore {
    fn new(objects: impl IntoIterator<Item = String>, failing: BTreeSet<String>) -> Self {
        Self {
            id: ObjectStoreId::parse(STORE).expect("test store id"),
            objects: Mutex::new(objects.into_iter().collect()),
            failing,
            refusing: AtomicBool::new(true),
        }
    }

    fn held(&self) -> usize {
        self.objects.lock().expect("objects").len()
    }
}

#[async_trait::async_trait]
impl ColdObjectStore for FlakyStore {
    fn store_id(&self) -> &ObjectStoreId {
        &self.id
    }

    async fn delete(&self, key: &str) -> Result<PurgeDeleted, StorageError> {
        if self.refusing.load(Ordering::SeqCst) && self.failing.contains(key) {
            return Err(StorageError::Unavailable(format!(
                "access denied for {key}\nretry later"
            )));
        }
        let removed = self.objects.lock().expect("objects").remove(key);
        Ok(PurgeDeleted::from_versions(u64::from(removed)))
    }
}

async fn fresh() -> TestResult<(String, PgStorage)> {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_core_db(&db_name).await?;
    let pg = PgStorage::connect_for_tests(db_url(&db_name)).await?;
    Ok((db_name, pg))
}

/// Owe `keys` in order, oldest first.
async fn owe(pool: &PgPool, keys: &[String]) -> TestResult {
    // Raw INSERT: no write path for cold_purge_pending reachable from test fixtures
    sqlx::query(
        "INSERT INTO proxiima_core.cold_purge_pending (object_key, owner_id, object_store, enqueued_at)
         SELECT key, NULL, $2, now() - interval '1 hour' + ord * interval '1 millisecond'
           FROM unnest($1::text[]) WITH ORDINALITY AS t(key, ord)",
    )
    .bind(keys)
    .bind(STORE)
    .execute(pool)
    .await?;
    Ok(())
}

/// An owner import's lease on `key`, ending `after` from now (a Postgres
/// interval; negative for one that has ended).
async fn lease(pool: &PgPool, key: &str, after: &str) -> TestResult {
    // Raw INSERT: the lease is written by the object store's placement.
    sqlx::query(
        "INSERT INTO proxiima_core.cold_purge_pending
            (object_key, owner_id, object_store, next_attempt_at, import_lease, lease_until)
         VALUES ($1, NULL, $2, now() + $3::interval, $4, now() + $3::interval)",
    )
    .bind(key)
    .bind(STORE)
    .bind(after)
    .bind(Uuid::now_v7())
    .execute(pool)
    .await?;
    Ok(())
}

/// Every debt's backoff ends, and so does each claim a failed deletion kept:
/// a refused deletion settles nothing, so its claim holds to its end.
async fn backoff_and_claims_end(pool: &PgPool) -> TestResult {
    sqlx::query(
        "UPDATE proxiima_core.cold_purge_pending
            SET next_attempt_at = now() - interval '1 second',
                purge_claimed_until = CASE WHEN purge_claimed_until IS NULL THEN NULL
                                           ELSE now() - interval '1 second' END",
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Wait until `drain` has finished, or waits on a lock another
/// transaction holds.
async fn finished_or_waiting(
    pool: &PgPool,
    drain: &tokio::task::JoinHandle<Result<ColdPurgeRetryOutcome, StorageError>>,
) -> TestResult {
    let patience = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        // Only this test's database: another test's lock wait is not the drain's.
        let waiting: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_locks l JOIN pg_stat_activity a USING (pid)
                             WHERE NOT l.granted AND a.datname = current_database())",
        )
        .fetch_one(pool)
        .await?;
        if waiting || drain.is_finished() {
            return Ok(());
        }
        if std::time::Instant::now() > patience {
            return Err("the drain neither finished nor waited".into());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Deletes from `objects`; the first deletion waits for `gate` once it has
/// told `entered`.
struct GatedStore {
    id: ObjectStoreId,
    objects: Mutex<BTreeSet<String>>,
    deletes: std::sync::atomic::AtomicUsize,
    entered: tokio::sync::Notify,
    gate: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl ColdObjectStore for GatedStore {
    fn store_id(&self) -> &ObjectStoreId {
        &self.id
    }

    async fn delete(&self, key: &str) -> Result<PurgeDeleted, StorageError> {
        if self.deletes.fetch_add(1, Ordering::SeqCst) == 0 {
            self.entered.notify_one();
            self.gate.notified().await;
        }
        let removed = self.objects.lock().expect("objects").remove(key);
        Ok(PurgeDeleted::from_versions(u64::from(removed)))
    }
}

async fn debt_count(pool: &PgPool) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM proxiima_core.cold_purge_pending")
            .fetch_one(pool)
            .await?,
    )
}

/// What a maintenance pass does: drain batches until nothing is due.
async fn pass(pg: &PgStorage, batch: i64) -> TestResult<(u64, ColdPurgeRetryOutcome)> {
    let mut purged = 0;
    for _ in 0..100 {
        let outcome = pg
            .retry_cold_object_purges(ColdPurgeRetryOptions::default().batch_size(batch))
            .await?;
        purged += outcome.purged + outcome.absent;
        if outcome.due == 0 {
            return Ok((purged, outcome));
        }
    }
    Err("a pass must end once nothing is due".into())
}

fn keys(range: std::ops::Range<usize>) -> Vec<String> {
    range.map(|i| format!("objects/k{i:03}")).collect()
}

/// Acceptance: 150 debts, the oldest 100 failing. One pass purges the 50 and
/// defers the 100; an immediate retry selects nothing; once the 100 are due
/// again and the store recovers, the next pass empties the queue.
#[tokio::test]
async fn failing_keys_give_way_to_the_rest_of_the_queue() -> TestResult {
    let (db_name, pg) = fresh().await?;
    let result: TestResult = async {
        let all = keys(0..150);
        let failing: BTreeSet<String> = keys(0..100).into_iter().collect();
        let store = Arc::new(FlakyStore::new(all.clone(), failing));
        let pg = pg.with_cold(store.clone());
        let pool = pg.pool_for_tests();
        owe(pool, &all).await?;

        let (purged, last) = pass(&pg, 100).await?;
        assert_eq!(purged, 50, "every key that can be deleted is");
        assert_eq!((last.due, last.deferred), (0, 100));
        assert_eq!(last.remaining(), 100);
        assert_eq!(store.held(), 100);

        let again = pg
            .retry_cold_object_purges(ColdPurgeRetryOptions::default().batch_size(100))
            .await?;
        assert_eq!(again.selected, 0, "a backed-off debt is not retried early");

        backoff_and_claims_end(pool).await?;
        store.refusing.store(false, Ordering::SeqCst);
        let (purged, last) = pass(&pg, 100).await?;
        assert_eq!(purged, 100);
        assert_eq!(last.remaining(), 0);
        assert_eq!(debt_count(pool).await?, 0);
        assert_eq!(store.held(), 0);
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result
}

/// An import that stopped after placing a file leaves its lease: the drain
/// passes it by while it runs, and removes the object once it ends.
#[tokio::test]
async fn a_stopped_imports_lease_is_purged_once_it_ends() -> TestResult {
    let (db_name, pg) = fresh().await?;
    let result: TestResult = async {
        let key = "objects/placed".to_owned();
        let store = Arc::new(FlakyStore::new([key.clone()], BTreeSet::new()));
        let pg = pg.with_cold(store.clone());
        let pool = pg.pool_for_tests();
        lease(pool, &key, "1 day").await?;

        let (purged, _) = pass(&pg, 10).await?;
        assert_eq!(purged, 0, "a running lease is not due");
        assert_eq!(store.held(), 1);

        sqlx::query(
            "UPDATE proxiima_core.cold_purge_pending
                SET lease_until = now() - interval '1 second',
                    next_attempt_at = now() - interval '1 second'",
        )
        .execute(pool)
        .await?;
        let (purged, _) = pass(&pg, 10).await?;
        assert_eq!(purged, 1);
        assert_eq!(store.held(), 0);
        assert_eq!(debt_count(pool).await?, 0);
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result
}

/// The same queue, one call at a time: a batch of 100 failures purges
/// nothing, and the very next call reaches the 50 behind them.
#[tokio::test]
async fn the_next_call_reaches_past_a_failed_batch() -> TestResult {
    let (db_name, pg) = fresh().await?;
    let result: TestResult = async {
        let all = keys(0..150);
        let failing: BTreeSet<String> = keys(0..100).into_iter().collect();
        let store = Arc::new(FlakyStore::new(all.clone(), failing));
        let pg = pg.with_cold(store.clone());
        owe(pg.pool_for_tests(), &all).await?;
        let options = ColdPurgeRetryOptions::default().batch_size(100);

        let first = pg.retry_cold_object_purges(options).await?;
        assert_eq!(
            (
                first.selected,
                first.purged,
                first.failed,
                first.deferred,
                first.due
            ),
            (100, 0, 100, 100, 50)
        );
        let second = pg.retry_cold_object_purges(options).await?;
        assert_eq!(
            (second.selected, second.purged, second.failed),
            (50, 50, 0),
            "no head-of-line block"
        );
        assert_eq!((second.due, second.deferred), (0, 100));
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result
}

/// The delay doubles per failure from the base, and a debt that keeps
/// failing is named with its owner and last error once it reaches the
/// threshold. A re-enqueue makes it due again but keeps its attempts.
#[tokio::test]
async fn a_debt_that_keeps_failing_is_named_stuck() -> TestResult {
    let (db_name, pg) = fresh().await?;
    let result: TestResult = async {
        let key = "objects/stuck".to_owned();
        let store = Arc::new(FlakyStore::new(
            [key.clone()],
            [key.clone()].into_iter().collect(),
        ));
        let pg = pg.with_cold(store.clone());
        let pool = pg.pool_for_tests();
        let owner = Uuid::now_v7();
        create_user(pool, UserId::new(owner)).await?;
        // Raw INSERT: no write path for cold_purge_pending reachable from test fixtures
        sqlx::query(
            "INSERT INTO proxiima_core.cold_purge_pending (object_key, owner_id, object_store)
             VALUES ($1, $2, $3)",
        )
        .bind(&key)
        .bind(owner)
        .bind(STORE)
        .execute(pool)
        .await?;

        let delays = async |pool: &PgPool| -> TestResult<(i32, i64)> {
            Ok(sqlx::query_as(
                "SELECT attempts,
                        round(extract(epoch FROM next_attempt_at - last_attempt_at))::bigint
                   FROM proxiima_core.cold_purge_pending",
            )
            .fetch_one(pool)
            .await?)
        };
        let options = ColdPurgeRetryOptions::default()
            .backoff_base(Duration::from_secs(10))
            .backoff_max(Duration::from_secs(25))
            .stuck_after(3);
        let mut seen = Vec::new();
        for _ in 0..3 {
            let outcome = pg.retry_cold_object_purges(options).await?;
            assert_eq!(outcome.failed, 1);
            seen.push(delays(pool).await?);
            backoff_and_claims_end(pool).await?;
        }
        assert_eq!(
            seen,
            vec![(1, 10), (2, 20), (3, 25)],
            "base, doubled, then capped"
        );
        let outcome = pg.retry_cold_object_purges(options.dry_run(true)).await?;
        assert_eq!(outcome.stuck_count, 1);
        let stuck = &outcome.stuck[0];
        assert_eq!(stuck.object_key, key);
        assert_eq!(stuck.owner_id.map(proxiima_core::OwnerId::into_inner), Some(owner));
        assert_eq!(stuck.attempts, 3);
        let error = stuck.last_error.as_deref().expect("last error kept");
        assert!(error.contains("access denied"), "{error}");
        assert!(!error.contains('\n'), "control characters are not stored: {error:?}");

        // A new erase owing the same key makes it due now; the attempts stay.
        sqlx::query(
            "UPDATE proxiima_core.cold_purge_pending SET next_attempt_at = now() + interval '1 hour'",
        )
        .execute(pool)
        .await?;
        // Raw INSERT: no write path for cold_purge_pending reachable from test fixtures
        sqlx::query(
            "INSERT INTO proxiima_core.cold_purge_pending (object_key, owner_id, object_store)
             VALUES ($1, $2, $3)
             ON CONFLICT (object_store, object_key) DO UPDATE
                SET enqueued_at = now(), next_attempt_at = now()",
        )
        .bind(&key)
        .bind(owner)
        .bind(STORE)
        .execute(pool)
        .await?;
        let renewed = pg.retry_cold_object_purges(options.dry_run(true)).await?;
        assert_eq!((renewed.due, renewed.stuck_count), (1, 1));

        sqlx::query("UPDATE proxiima_core.cold_purge_pending SET attempts = 41")
            .execute(pool)
            .await?;
        let exponent_limited = options
            .backoff_base(Duration::from_secs(1))
            .backoff_max(Duration::from_secs(1 << 42));
        let outcome = pg.retry_cold_object_purges(exponent_limited).await?;
        assert_eq!(outcome.failed, 1);
        assert_eq!(delays(pool).await?, (42, 1 << 40));
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result
}

/// A key that holds nothing clears its debt and is counted apart; a dry run
/// selects only due debts and writes nothing.
#[tokio::test]
async fn absent_keys_clear_and_a_dry_run_writes_nothing() -> TestResult {
    let (db_name, pg) = fresh().await?;
    let result: TestResult = async {
        let held = keys(0..2);
        let store = Arc::new(FlakyStore::new(held.clone(), BTreeSet::new()));
        let pg = pg.with_cold(store.clone());
        let pool = pg.pool_for_tests();
        let owed = keys(0..5);
        owe(pool, &owed).await?;
        sqlx::query(
            "UPDATE proxiima_core.cold_purge_pending
                SET next_attempt_at = now() + interval '1 hour', attempts = 1
              WHERE object_key = $1",
        )
        .bind(&owed[4])
        .execute(pool)
        .await?;
        let snapshot = async |pool: &PgPool| -> TestResult<Vec<(String, i32, String)>> {
            Ok(sqlx::query_as(
                "SELECT object_key, attempts, next_attempt_at::text
                   FROM proxiima_core.cold_purge_pending ORDER BY object_key",
            )
            .fetch_all(pool)
            .await?)
        };
        let before = snapshot(pool).await?;
        let dry = pg
            .retry_cold_object_purges(ColdPurgeRetryOptions::default().dry_run(true))
            .await?;
        assert_eq!((dry.selected, dry.due, dry.deferred), (4, 4, 1));
        assert!(dry.dry_run);
        assert_eq!(snapshot(pool).await?, before, "a dry run writes nothing");
        assert_eq!(store.held(), 2);

        let drained = pg
            .retry_cold_object_purges(ColdPurgeRetryOptions::default())
            .await?;
        assert_eq!(
            (
                drained.selected,
                drained.purged,
                drained.absent,
                drained.failed
            ),
            (4, 2, 2, 0)
        );
        assert_eq!((drained.due, drained.deferred), (0, 1));
        assert_eq!(debt_count(pool).await?, 1);
        assert_eq!(store.held(), 0);
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result
}

/// A batch size or stuck threshold of zero is refused.
#[tokio::test]
async fn non_positive_options_are_refused() -> TestResult {
    let (db_name, pg) = fresh().await?;
    let result: TestResult = async {
        let pg = pg.with_cold(Arc::new(FlakyStore::new([], BTreeSet::new())));
        for options in [
            ColdPurgeRetryOptions::default().batch_size(0),
            ColdPurgeRetryOptions::default().stuck_after(0),
        ] {
            let error = pg
                .retry_cold_object_purges(options)
                .await
                .expect_err("refused");
            assert!(
                matches!(error, StorageError::ConstraintViolation(_)),
                "{error:?}"
            );
        }
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result
}

/// The in-process pass drains batch after batch until nothing is due, and
/// a pass that finds the storage maintenance lease held skips with only the
/// census: the same lease `maintain-storage` takes.
#[tokio::test]
async fn an_object_purge_pass_drains_or_skips_under_the_maintenance_lock() -> TestResult {
    let (db_name, pg) = fresh().await?;
    let result: TestResult = async {
        let all = keys(0..150);
        let failing: BTreeSet<String> = keys(0..10).into_iter().collect();
        let store = Arc::new(FlakyStore::new(all.clone(), failing));
        let pg = pg.with_cold(store.clone());
        owe(pg.pool_for_tests(), &all).await?;
        // Raw INSERT: no write path for cold_purge_pending reachable from test fixtures
        sqlx::query(
            "INSERT INTO proxiima_core.cold_purge_pending (object_key, owner_id, object_store)
             VALUES ('objects/elsewhere', NULL, 's3:aws/other')",
        )
        .execute(pg.pool_for_tests())
        .await?;
        let options = ColdPurgeRetryOptions::default().batch_size(40);

        let held = pg
            .try_storage_maintenance_lock()
            .await?
            .expect("nobody else holds the lock");
        let skipped = pg.run_object_purge_pass(options, 100).await?;
        assert!(skipped.skipped);
        assert_eq!(
            (
                skipped.batches,
                skipped.purged,
                skipped.due,
                skipped.foreign
            ),
            (0, 0, 150, 1),
            "a skipped pass reports the census and touches nothing"
        );
        assert_eq!(store.held(), 150);
        held.release().await?;

        let pass = pg.run_object_purge_pass(options, 100).await?;
        assert!(!pass.skipped);
        assert_eq!(pass.batches, 4, "150 due keys in batches of 40");
        assert_eq!((pass.purged, pass.failed), (140, 10));
        assert_eq!((pass.due, pass.deferred, pass.owed()), (0, 10, 10));
        assert_eq!((pass.foreign, pass.stuck_count), (1, 0));
        assert_eq!(store.held(), 10);
        assert_eq!(debt_count(pg.pool_for_tests()).await?, 11);
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result
}

#[tokio::test]
async fn persisted_debt_bounds_match_the_ledger() -> TestResult {
    let (db_name, pg) = fresh().await?;
    let result: TestResult = async {
        const STORE_MAX: usize = proxiima_core::ledger!(Proxiima.ObjectMaintenance.storeIdMaxBytes);
        const ERROR_MAX: usize =
            proxiima_core::ledger!(Proxiima.ObjectMaintenance.purgeErrorMaxBytes);
        let pool = pg.pool_for_tests();
        let error_at_limit = format!("{}{}", "é".repeat(ERROR_MAX / 2), "a".repeat(ERROR_MAX % 2));
        owe(pool, &keys(0..1)).await?;
        sqlx::query(
            "UPDATE proxiima_core.cold_purge_pending SET object_store = $1, last_error = $2",
        )
        .bind(format!("test:{}", "a".repeat(STORE_MAX - "test:".len())))
        .bind("é".repeat(ERROR_MAX / 'é'.len_utf8()))
        .execute(pool)
        .await?;
        for (sql, value) in [
            (
                "UPDATE proxiima_core.cold_purge_pending SET object_store = $1",
                format!("test:{}", "a".repeat(STORE_MAX + 1 - "test:".len())),
            ),
            (
                "UPDATE proxiima_core.cold_purge_pending SET last_error = $1",
                format!("{error_at_limit}a"),
            ),
        ] {
            let error = sqlx::query(sql)
                .bind(value)
                .execute(pool)
                .await
                .expect_err("one byte over the limit");
            assert_eq!(
                error
                    .as_database_error()
                    .and_then(sqlx::error::DatabaseError::code)
                    .as_deref(),
                Some("23514")
            );
        }
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result
}

/// An import's lease ends while the import's transaction holds it and
/// writes the receipt naming its key. The drain waits for that commit, then
/// finds the receipt and keeps the object.
#[tokio::test]
async fn a_drain_waits_for_the_import_holding_its_lease() -> TestResult {
    let (db_name, pg) = fresh().await?;
    let result: TestResult = async {
        let key = "objects/imported".to_owned();
        let store = Arc::new(FlakyStore::new([key.clone()], BTreeSet::new()));
        let pg = pg.with_cold(store.clone());
        let pool = pg.pool_for_tests();
        let user = UserId::new(Uuid::now_v7());
        create_user(pool, user).await?;
        lease(pool, &key, "-1 second").await?;

        // The import's commit: its lease rows locked, its receipt written.
        let mut import = pool.begin().await?;
        sqlx::query(
            "SELECT 1 FROM proxiima_core.cold_purge_pending WHERE object_key = $1 FOR UPDATE",
        )
        .bind(&key)
        .execute(import.as_mut())
        .await?;
        // Raw INSERT: the import writes these rows in production.
        let blob_id: Uuid = sqlx::query_scalar(
            "INSERT INTO proxiima_core.blob (owner_id, schema_id, content_hash)
             VALUES ($1, 'core/uploaded-blob-v1', $2) RETURNING blob_id",
        )
        .bind(user.into_inner())
        .bind([5_u8; 32].as_slice())
        .fetch_one(import.as_mut())
        .await?;
        sqlx::query(
            "INSERT INTO proxiima_core.blob_uploads
                (owner_id, bucket, object_store, object_key, filename, mime,
                 expected_byte_len, status, blob_id, sha256, content_hash, expires_at,
                 completed_at)
             VALUES ($1, 'bucket', $2, $3, 'oven.pdf', 'application/pdf', 4,
                     'completed', $4, $5, $6, now() + interval '1 hour', now())",
        )
        .bind(user.into_inner())
        .bind(STORE)
        .bind(&key)
        .bind(blob_id)
        .bind([2_u8; 32].as_slice())
        .bind([5_u8; 32].as_slice())
        .execute(import.as_mut())
        .await?;

        let drain = tokio::spawn({
            let pg = pg.clone();
            async move {
                pg.retry_cold_object_purges(ColdPurgeRetryOptions::default())
                    .await
            }
        });
        finished_or_waiting(pool, &drain).await?;
        import.commit().await?;
        drain.await??;

        assert_eq!(store.held(), 1, "the imported object stays");
        assert_eq!(debt_count(pool).await?, 0);
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result
}

/// Two drains reach one due debt. The first claims it and deletes; the
/// second leaves the key to it, so no deletion outlives the debt it settles.
#[tokio::test]
async fn one_drain_holds_a_deletion_in_flight() -> TestResult {
    let (db_name, pg) = fresh().await?;
    let result: TestResult = async {
        let key = "objects/erased".to_owned();
        let store = Arc::new(GatedStore {
            id: ObjectStoreId::parse(STORE).expect("test store id"),
            objects: Mutex::new(BTreeSet::from([key.clone()])),
            deletes: std::sync::atomic::AtomicUsize::new(0),
            entered: tokio::sync::Notify::new(),
            gate: tokio::sync::Notify::new(),
        });
        let pg = pg.with_cold(store.clone());
        let pool = pg.pool_for_tests();
        owe(pool, std::slice::from_ref(&key)).await?;

        let first = tokio::spawn({
            let pg = pg.clone();
            async move {
                pg.retry_cold_object_purges(ColdPurgeRetryOptions::default())
                    .await
            }
        });
        store.entered.notified().await;
        let second = pg
            .retry_cold_object_purges(ColdPurgeRetryOptions::default())
            .await?;
        assert_eq!(second.purged + second.absent, 0, "{second:?}");
        assert_eq!(store.deletes.load(Ordering::SeqCst), 1);

        store.gate.notify_one();
        first.await??;
        assert_eq!(store.deletes.load(Ordering::SeqCst), 1);
        assert_eq!(debt_count(pool).await?, 0);
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result
}

/// A drain's plan names a debt another drain retires while this one waits
/// for its row, and a fresh debt for the same key arrives in the same
/// commit. This drain locked nothing, so it leaves the fresh debt to its own
/// drain and deletes nothing.
#[tokio::test]
async fn a_stale_plan_leaves_a_fresh_debt_to_its_own_drain() -> TestResult {
    let (db_name, pg) = fresh().await?;
    let result: TestResult = async {
        let key = "objects/renewed".to_owned();
        let store = Arc::new(FlakyStore::new([key.clone()], BTreeSet::new()));
        let pg = pg.with_cold(store.clone());
        let pool = pg.pool_for_tests();
        owe(pool, std::slice::from_ref(&key)).await?;

        let mut retire = pool.begin().await?;
        sqlx::query("DELETE FROM proxiima_core.cold_purge_pending WHERE object_key = $1")
            .bind(&key)
            .execute(retire.as_mut())
            .await?;
        let drain = tokio::spawn({
            let pg = pg.clone();
            async move {
                pg.retry_cold_object_purges(ColdPurgeRetryOptions::default())
                    .await
            }
        });
        finished_or_waiting(pool, &drain).await?;
        sqlx::query(
            "INSERT INTO proxiima_core.cold_purge_pending (object_key, owner_id, object_store)
             VALUES ($1, NULL, $2)",
        )
        .bind(&key)
        .bind(STORE)
        .execute(retire.as_mut())
        .await?;
        retire.commit().await?;
        drain.await??;

        assert_eq!(store.held(), 1, "the stale drain deleted nothing");
        assert_eq!(
            debt_count(pool).await?,
            1,
            "the fresh debt waits for its drain"
        );
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result
}

/// A deletion that never answers.
struct HangingStore {
    id: ObjectStoreId,
    deadline: ObjectCallDeadline,
    deletes: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl ColdObjectStore for HangingStore {
    fn store_id(&self) -> &ObjectStoreId {
        &self.id
    }

    async fn delete(&self, _key: &str) -> Result<PurgeDeleted, StorageError> {
        self.deletes.fetch_add(1, Ordering::SeqCst);
        std::future::pending().await
    }

    fn deadline(&self) -> ObjectCallDeadline {
        self.deadline
    }
}

/// A deletion that outlasts the store's deadline is abandoned, and its
/// claim kept to its end: no other drain deletes the key meanwhile, even
/// once the debt's backoff has run out.
#[tokio::test]
async fn a_deletion_past_its_deadline_is_abandoned_and_keeps_its_claim() -> TestResult {
    let (db_name, pg) = fresh().await?;
    let result: TestResult = async {
        let key = "objects/stalled".to_owned();
        let store = Arc::new(HangingStore {
            id: ObjectStoreId::parse(STORE).expect("test store id"),
            deadline: ObjectCallDeadline::new(Duration::from_secs(2))?,
            deletes: std::sync::atomic::AtomicUsize::new(0),
        });
        let pg = pg.with_cold(store.clone());
        let pool = pg.pool_for_tests();
        owe(pool, std::slice::from_ref(&key)).await?;

        let first = tokio::time::timeout(
            Duration::from_secs(30),
            pg.retry_cold_object_purges(ColdPurgeRetryOptions::default()),
        )
        .await
        .map_err(|_| "the drain waited on a deletion past its deadline")??;
        assert_eq!(first.failed, 1, "{first:?}");
        let claimed: bool = sqlx::query_scalar(
            "SELECT purge_claimed_until IS NOT NULL FROM proxiima_core.cold_purge_pending",
        )
        .fetch_one(pool)
        .await?;
        assert!(claimed, "the claim outlives the abandoned deletion");

        sqlx::query(
            "UPDATE proxiima_core.cold_purge_pending
                SET next_attempt_at = now() - interval '1 second'",
        )
        .execute(pool)
        .await?;
        pg.retry_cold_object_purges(ColdPurgeRetryOptions::default())
            .await?;
        assert_eq!(store.deletes.load(Ordering::SeqCst), 1);
        assert_eq!(debt_count(pool).await?, 1);
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result
}

/// Applies every deletion, and answers it with an error while
/// `answers_lost` is set, as a provider whose reply never reached the
/// caller.
struct ApplyingStore {
    id: ObjectStoreId,
    deadline: ObjectCallDeadline,
    objects: Mutex<BTreeSet<String>>,
    deletes: std::sync::atomic::AtomicUsize,
    answers_lost: AtomicBool,
}

impl ApplyingStore {
    fn new(objects: impl IntoIterator<Item = String>) -> TestResult<Self> {
        Ok(Self {
            id: ObjectStoreId::parse(STORE)?,
            deadline: ObjectCallDeadline::new(Duration::from_secs(1))?,
            objects: Mutex::new(objects.into_iter().collect()),
            deletes: std::sync::atomic::AtomicUsize::new(0),
            answers_lost: AtomicBool::new(false),
        })
    }
}

#[async_trait::async_trait]
impl ColdObjectStore for ApplyingStore {
    fn store_id(&self) -> &ObjectStoreId {
        &self.id
    }

    async fn delete(&self, key: &str) -> Result<PurgeDeleted, StorageError> {
        self.deletes.fetch_add(1, Ordering::SeqCst);
        let removed = self.objects.lock().expect("objects").remove(key);
        if self.answers_lost.load(Ordering::SeqCst) {
            return Err(StorageError::Unavailable("the answer was lost".into()));
        }
        Ok(PurgeDeleted::from_versions(u64::from(removed)))
    }

    fn deadline(&self) -> ObjectCallDeadline {
        self.deadline
    }
}

/// Whether the one debt's claim is held.
async fn claimed(pool: &PgPool) -> TestResult<bool> {
    Ok(sqlx::query_scalar(
        "SELECT purge_claimed_until IS NOT NULL FROM proxiima_core.cold_purge_pending",
    )
    .fetch_one(pool)
    .await?)
}

/// A deletion the store applied but answered with an error settles nothing:
/// the claim holds to its end, so no drain sends the deletion meanwhile, and
/// the drain after it sends the deletion again and settles on its success.
#[tokio::test]
async fn an_ambiguous_deletion_keeps_its_claim_and_is_sent_again() -> TestResult {
    let (db_name, pg) = fresh().await?;
    let result: TestResult = async {
        let key = "objects/ambiguous".to_owned();
        let store = Arc::new(ApplyingStore::new([key.clone()])?);
        store.answers_lost.store(true, Ordering::SeqCst);
        let pg = pg.with_cold(store.clone());
        let pool = pg.pool_for_tests();
        owe(pool, std::slice::from_ref(&key)).await?;

        let first = pg
            .retry_cold_object_purges(ColdPurgeRetryOptions::default())
            .await?;
        assert_eq!(first.failed, 1, "{first:?}");
        assert!(claimed(pool).await?, "an uncertain answer keeps the claim");
        assert_eq!(debt_count(pool).await?, 1, "and the debt");

        // The backoff runs out before the claim does: nothing is sent.
        sqlx::query(
            "UPDATE proxiima_core.cold_purge_pending
                SET next_attempt_at = now() - interval '1 second'",
        )
        .execute(pool)
        .await?;
        pg.retry_cold_object_purges(ColdPurgeRetryOptions::default())
            .await?;
        assert_eq!(store.deletes.load(Ordering::SeqCst), 1);

        // The claim ends: the deletion is sent again and its success settles.
        store.answers_lost.store(false, Ordering::SeqCst);
        sqlx::query(
            "UPDATE proxiima_core.cold_purge_pending
                SET purge_claimed_until = now() - interval '1 second'",
        )
        .execute(pool)
        .await?;
        let last = pg
            .retry_cold_object_purges(ColdPurgeRetryOptions::default())
            .await?;
        assert_eq!(store.deletes.load(Ordering::SeqCst), 2);
        assert_eq!(debt_count(pool).await?, 0, "{last:?}");
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result
}

/// A claim whose commit took longer than the claim leaves too little of it
/// to send the deletion in: the drain sends nothing, and the debt and its
/// claim stay for the next drain.
#[tokio::test]
async fn a_claim_that_ran_out_before_dispatch_sends_nothing() -> TestResult {
    let (db_name, pg) = fresh().await?;
    let result: TestResult = async {
        let key = "objects/late".to_owned();
        let store = Arc::new(ApplyingStore::new([key.clone()])?);
        let pg = pg.with_cold(store.clone());
        let pool = pg.pool_for_tests();
        owe(pool, std::slice::from_ref(&key)).await?;
        // The claim's commit outlasts the claim, three deadlines of 1 s.
        sqlx::raw_sql(
            "CREATE FUNCTION public.slow_claim_commit() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN PERFORM pg_sleep(3.5); RETURN NULL; END $$;
             CREATE CONSTRAINT TRIGGER slow_claim_commit
                 AFTER UPDATE ON proxiima_core.cold_purge_pending
                 DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
                 WHEN (OLD.purge_claimed_until IS NULL AND NEW.purge_claimed_until IS NOT NULL)
                 EXECUTE FUNCTION public.slow_claim_commit();",
        )
        .execute(pool)
        .await?;

        let outcome = pg
            .retry_cold_object_purges(ColdPurgeRetryOptions::default())
            .await?;
        assert_eq!(outcome.failed, 1, "{outcome:?}");
        assert_eq!(store.deletes.load(Ordering::SeqCst), 0, "nothing was sent");
        assert!(claimed(pool).await?);
        assert_eq!(debt_count(pool).await?, 1);
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result
}
