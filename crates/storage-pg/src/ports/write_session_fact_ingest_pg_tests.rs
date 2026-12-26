//! What a write session's Fact admissions take from Postgres: an unpinned
//! Fact takes no pin-target lock, a session fences its Owner once, a route an
//! Owner's minimum has passed is refused again, and the unpinned-Fact path of
//! `memory_pin_checks` still waits on a held version lock and refuses a Goal
//! or erased target.
#![allow(clippy::too_many_lines)]

use std::time::Duration;

use proxiima_core::storage_ports::{OwnerWritePermit, WriteSession};
use proxiima_core::verbs::fact_ingest::{AuthorizedFactWrite, FactIngestOutcome, FactWriteCommand};
use proxiima_core::verbs::idempotency::{ContentFingerprint, IdempotencyKey, KeyScope, RequestKey};
use proxiima_core::{
    EmbeddingDim, EmbeddingSpace, MemoryKind, OwnerId, SchemaId, SchemaVersion, StorageError,
    UserId, WriteSpaces,
};
use proxiima_pg_testkit::{db_url, drop_db};
use uuid::Uuid;

use super::PgWriteSession;
use crate::PgStorage;
use crate::test_fixtures::create_core_db;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const SOURCE: &str = "proxiima-test/efficiency";

fn fact(key: &str) -> FactWriteCommand {
    FactWriteCommand {
        schema_id: SchemaId::new("core/test-fact-v1".to_owned()),
        schema_version: SchemaVersion::new(1),
        handle: None,
        source_id: Some(SOURCE.to_owned()),
        ingest_key: Some(key.to_owned()),
        payload: Vec::new(),
        rendered_text: Some(format!("fact {key}")),
        lexical_language: None,
        receipt: None,
        occurred_at: None,
        citation: None,
        additional_references: Vec::new(),
        refs: Vec::new(),
        blob_id: None,
        kind: MemoryKind::Fact,
        request: None,
    }
}

fn authorized(owner: OwnerId, draft: FactWriteCommand) -> AuthorizedFactWrite {
    AuthorizedFactWrite::new_for_tests(
        OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact),
        draft,
        None,
        Vec::new(),
    )
}

fn routed(owner: OwnerId, revision: u64) -> WriteSpaces {
    WriteSpaces::new(
        owner,
        vec![EmbeddingSpace::new("efficiency-model", EmbeddingDim::D1024)],
        Some(revision),
    )
}

/// A write session whose transaction tracks every function call, and the
/// calls its connection had already counted when it began: a backend keeps
/// the counts of earlier transactions pending in
/// `pg_stat_xact_user_functions` until it reports them while idle, which it
/// never does inside a transaction.
struct CountedSession {
    session: PgWriteSession,
    before: std::collections::HashMap<String, i64>,
}

async fn function_calls(
    session: &mut PgWriteSession,
) -> Result<std::collections::HashMap<String, i64>, StorageError> {
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT funcname::text, calls FROM pg_stat_xact_user_functions
          WHERE schemaname = 'proxiima_core'",
    )
    .fetch_all(session.tx_mut()?.as_mut())
    .await
    .map_err(crate::error::map_err)?;
    Ok(rows.into_iter().collect())
}

async fn counted_session(pg: &PgStorage, owner: OwnerId) -> Result<CountedSession, StorageError> {
    let permit = OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact);
    let mut tx = crate::owner_scope::begin_owner_transaction(
        pg.pool_for_tests(),
        crate::owner_scope::require_owner_scope(permit.owner_scope())?,
    )
    .await?;
    sqlx::query("SET LOCAL track_functions = 'all'")
        .execute(&mut *tx)
        .await
        .map_err(crate::error::map_err)?;
    let mut session = pg.write_session(tx, false);
    let before = function_calls(&mut session).await?;
    Ok(CountedSession { session, before })
}

impl CountedSession {
    /// How often this session called `proxiima_core.<function>`.
    async fn calls(&mut self, function: &str) -> Result<i64, StorageError> {
        let now = function_calls(&mut self.session).await?;
        Ok(now.get(function).copied().unwrap_or(0)
            - self.before.get(function).copied().unwrap_or(0))
    }

    async fn ingest(
        &mut self,
        owner: OwnerId,
        draft: FactWriteCommand,
        spaces: &WriteSpaces,
    ) -> Result<FactIngestOutcome, StorageError> {
        self.session
            .ingest_authorized_fact(&authorized(owner, draft), spaces)
            .await
    }

    async fn commit(self) -> Result<(), StorageError> {
        Box::new(self.session).commit().await
    }
}

async fn with_db<F, Fut>(test: F) -> TestResult
where
    F: FnOnce(PgStorage) -> Fut,
    Fut: std::future::Future<Output = TestResult>,
{
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_core_db(&db_name).await?;
    let result = async {
        let pg = PgStorage::connect_for_tests(db_url(&db_name)).await?;
        test(pg).await
    }
    .await;
    drop_db(&db_name).await?;
    result
}

fn new_owner() -> OwnerId {
    OwnerId::from(UserId::new(Uuid::now_v7()))
}

#[tokio::test]
async fn a_session_of_unpinned_facts_fences_its_owner_once_and_locks_no_pin_target() -> TestResult {
    with_db(|pg| async move {
        let owner = new_owner();
        let spaces = routed(owner, 1);
        let mut session = counted_session(&pg, owner).await?;
        let mut written = Vec::new();
        for n in 0..64 {
            let outcome = session
                .ingest(owner, fact(&format!("batch-{n}")), &spaces)
                .await?;
            assert!(!outcome.idempotent_replay);
            written.push(outcome.memory_id.into_inner());
        }
        assert_eq!(session.calls("lock_pin_targets").await?, 0);
        assert_eq!(session.calls("lock_owner_fences").await?, 1);
        session.commit().await?;

        let stored: i64 =
            sqlx::query_scalar("SELECT count(*) FROM proxiima_core.memory WHERE t = ANY ($1)")
                .bind(&written)
                .fetch_one(pg.pool_for_tests())
                .await?;
        assert_eq!(stored, 64);
        let jobs: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM proxiima_core.embedding_jobs WHERE entity_id = ANY ($1)",
        )
        .bind(&written)
        .fetch_one(pg.pool_for_tests())
        .await?;
        assert_eq!(jobs, 64, "every Fact of the session queued its embedding");

        // A replay of the whole batch answers each Fact it wrote.
        let mut replay = counted_session(&pg, owner).await?;
        for (n, t) in written.iter().enumerate() {
            let outcome = replay
                .ingest(owner, fact(&format!("batch-{n}")), &spaces)
                .await?;
            assert!(outcome.idempotent_replay);
            assert_eq!(outcome.memory_id.into_inner(), *t);
        }
        replay.commit().await?;

        let mut single = counted_session(&pg, owner).await?;
        single.ingest(owner, fact("single"), &spaces).await?;
        assert_eq!(single.calls("lock_pin_targets").await?, 0);
        assert_eq!(single.calls("lock_owner_fences").await?, 1);
        single.commit().await?;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_pinning_or_appending_fact_still_locks_its_targets() -> TestResult {
    with_db(|pg| async move {
        let owner = new_owner();
        let spaces = routed(owner, 1);
        let mut session = counted_session(&pg, owner).await?;
        let first = session.ingest(owner, fact("pinned"), &spaces).await?;
        session.commit().await?;

        let mut session = counted_session(&pg, owner).await?;
        let mut pinning = fact("pinning");
        pinning.refs = vec![first.memory_id.into_inner()];
        let pinned = session.ingest(owner, pinning, &spaces).await?;
        assert!(session.calls("lock_pin_targets").await? >= 1);
        session.commit().await?;
        let refs: Vec<Uuid> =
            sqlx::query_scalar("SELECT refs FROM proxiima_core.memory WHERE t = $1")
                .bind(pinned.memory_id.into_inner())
                .fetch_one(pg.pool_for_tests())
                .await?;
        assert_eq!(refs, vec![first.memory_id.into_inner()]);

        let mut session = counted_session(&pg, owner).await?;
        let mut append = fact("append");
        append.handle = Some(first.handle);
        let appended = session.ingest(owner, append, &spaces).await?;
        assert!(session.calls("lock_pin_targets").await? >= 1);
        assert_eq!(appended.handle, first.handle);
        assert_eq!(appended.displaced, Some(first.memory_id));
        session.commit().await?;
        let head: Uuid =
            sqlx::query_scalar("SELECT t FROM proxiima_core.memory_head WHERE handle = $1")
                .bind(first.handle)
                .fetch_one(pg.pool_for_tests())
                .await?;
        assert_eq!(head, appended.memory_id.into_inner());
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_route_the_session_raised_the_minimum_past_is_refused_again() -> TestResult {
    with_db(|pg| async move {
        let owner = new_owner();
        let mut session = counted_session(&pg, owner).await?;
        session
            .ingest(owner, fact("at-five"), &routed(owner, 5))
            .await?;
        session
            .ingest(owner, fact("at-six"), &routed(owner, 6))
            .await?;
        // The cached route is the latest one: an identical write still lands.
        session
            .ingest(owner, fact("at-six-again"), &routed(owner, 6))
            .await?;
        let stale = session
            .ingest(owner, fact("at-five-again"), &routed(owner, 5))
            .await;
        assert!(
            matches!(stale, Err(StorageError::RouteRevisionStale(_))),
            "{stale:?}"
        );
        Ok(())
    })
    .await
}

/// An erase of a request ledger's source keeps every write that would claim a
/// key there out until it ends.
#[tokio::test]
async fn a_keyed_write_waits_for_its_ledgers_source_fence() -> TestResult {
    with_db(|pg| async move {
        let owner = new_owner();
        let scope = KeyScope::Note;
        let keyed = |key: &str| {
            let mut draft = fact(key);
            draft.request = Some(RequestKey::new(
                scope,
                IdempotencyKey::new(key).expect("valid key"),
                ContentFingerprint::builder(scope).text("key", key).build(),
            ));
            draft
        };
        let mut eraser = pg.pool_for_tests().begin().await?;
        crate::access::fences::lock_source_fence_exclusive_tx(
            &mut eraser,
            &owner,
            &scope.ledger_source(),
        )
        .await?;
        let mut session = counted_session(&pg, owner).await?;
        let spaces = routed(owner, 1);
        let mut write = Box::pin(session.ingest(owner, keyed("first"), &spaces));
        tokio::select! {
            early = &mut write => panic!("wrote past the fence: {early:?}"),
            () = tokio::time::sleep(Duration::from_millis(300)) => {}
        }
        eraser.rollback().await?;
        write.as_mut().await?;
        drop(write);
        session.ingest(owner, keyed("second"), &spaces).await?;
        Ok(())
    })
    .await
}

/// The minimum a session answers without asking is the stored one, whatever
/// route its last write took.
#[tokio::test]
async fn a_session_answers_its_owners_stored_minimum_after_every_route() -> TestResult {
    with_db(|pg| async move {
        let owner = new_owner();
        let mut session = counted_session(&pg, owner).await?;
        for (key, spaces, minimum) in [
            ("unrouted", WriteSpaces::unrouted(owner), None),
            ("at-five", routed(owner, 5), Some(5)),
            ("declined", WriteSpaces::declined(), Some(5)),
            ("unrouted-again", WriteSpaces::unrouted(owner), Some(5)),
            ("at-six", routed(owner, 6), Some(6)),
        ] {
            session.ingest(owner, fact(key), &spaces).await?;
            let session = &mut session.session;
            let stored = crate::verbs::fact_embeddings::route_min_revision_tx(
                session.tx_mut()?.as_mut(),
                &owner,
            )
            .await?;
            assert_eq!(stored, minimum, "{key}");
            assert_eq!(
                session.embedding_route_min_revision(&owner).await?,
                minimum,
                "{key}"
            );
        }
        Ok(())
    })
    .await
}

const FORGET_LOCK: &str =
    "SELECT pg_advisory_xact_lock(hashtextextended('proxiima-forget:' || $1::text, 0))";

/// Insert one unpinned Fact at `t` under a new handle, through the triggers.
async fn insert_unpinned_fact(
    conn: &mut sqlx::PgConnection,
    owner: Uuid,
    t: Uuid,
) -> Result<(), sqlx::Error> {
    let handle = Uuid::now_v7();
    // Raw INSERT on purpose: the trigger under test runs on the row itself.
    sqlx::query(
        "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
         VALUES ($1, 'fact', 'core/test-fact-v1', $2, $3)",
    )
    .bind(handle)
    .bind(owner)
    .bind(t)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO proxiima_core.memory
             (handle, t, kind, owner_id, schema_id, occurred_at, \"by\", via)
         VALUES ($1, $2, 'fact', $3, 'core/test-fact-v1', now(), $3, NULL)",
    )
    .bind(handle)
    .bind(t)
    .bind(owner)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

#[tokio::test]
async fn an_unpinned_fact_waits_for_a_held_version_lock() -> TestResult {
    with_db(|pg| async move {
        let pool = pg.pool_for_tests().clone();
        let owner = new_owner();
        crate::access::owner_registry::ensure_owner_row(&mut *pool.acquire().await?, &owner)
            .await?;
        let t = proxiima_core::new_memory_uuid(1);
        let mut holder = pool.begin().await?;
        sqlx::query(FORGET_LOCK)
            .bind(t)
            .execute(&mut *holder)
            .await?;

        let writer_pool = pool.clone();
        let writer = tokio::spawn(async move {
            let mut tx = writer_pool.begin().await?;
            insert_unpinned_fact(&mut tx, owner.into_inner(), t).await?;
            tx.commit().await
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !writer.is_finished(),
            "the insert must wait for the held version lock"
        );
        holder.commit().await?;
        tokio::time::timeout(Duration::from_secs(10), writer)
            .await
            .expect("the insert resumes once the lock is released")??;
        let stored: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM proxiima_core.memory WHERE t = $1)")
                .bind(t)
                .fetch_one(&pool)
                .await?;
        assert!(stored);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn an_unpinned_fact_at_a_goal_or_erased_target_is_refused() -> TestResult {
    with_db(|pg| async move {
        let pool = pg.pool_for_tests().clone();
        let owner = new_owner();
        crate::access::owner_registry::ensure_owner_row(&mut *pool.acquire().await?, &owner)
            .await?;
        let goal_t = Uuid::now_v7();
        let erased_t = Uuid::now_v7();
        let mut seed = pool.begin().await?;
        // Raw rows with triggers off on purpose: only the `t` they hold
        // matters, and the erased witness has no other writer than a deletion.
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *seed)
            .await?;
        sqlx::query(
            "INSERT INTO proxiima_core.goal
                 (handle, t, owner_id, schema_id, title, text, state, request_id, \"by\")
             VALUES ($1, $1, $2, 'core/goal-v1', 'Goal', 'Body', 'Active', 'efficiency-goal', $2)",
        )
        .bind(goal_t)
        .bind(owner.into_inner())
        .execute(&mut *seed)
        .await?;
        sqlx::query("INSERT INTO proxiima_core.erased_pin_target (t, kind) VALUES ($1, 'fact')")
            .bind(erased_t)
            .execute(&mut *seed)
            .await?;
        seed.commit().await?;

        for t in [goal_t, erased_t] {
            let mut tx = pool.begin().await?;
            let refused = insert_unpinned_fact(&mut tx, owner.into_inner(), t).await;
            let named = refused
                .as_ref()
                .err()
                .and_then(|err| err.as_database_error())
                .map(|err| {
                    (
                        err.code().map(std::borrow::Cow::into_owned),
                        err.constraint().map(str::to_owned),
                    )
                });
            assert_eq!(
                named,
                Some((Some("PX001".to_owned()), Some("version_taken".to_owned()))),
                "{refused:?}"
            );
            tx.rollback().await?;
        }
        Ok(())
    })
    .await
}
