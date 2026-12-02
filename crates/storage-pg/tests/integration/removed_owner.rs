//! A whole personal owner erase marks the person removed, and a write for a
//! removed person is refused (`Proxiima.ErasureExport.removedOwnerOrder`).

use std::time::Duration;

use proxiima_core::owner_inverse::{
    EraseAuthorization, OwnerEraseOutcome, OwnerEraseRefusal, OwnerEraseTarget, OwnerSurfaces,
};
use proxiima_core::storage_ports::{
    FactIngestPort, GroupMovePermit, InMemoryVectorIndex, OwnerInversePort, OwnerTransferPort,
    OwnerWritePermit, SourceCursorPort,
};
use proxiima_core::verbs::fact_ingest::FactWriteCommand;
use proxiima_core::{
    EntityId, GroupId, MemoryId, MemoryKind, OwnerId, Relation, SchemaId, SchemaVersion, SourceId,
    SqlText, StorageError, StorageRule, UserId, WriteSpaces,
};
use proxiima_pg_testkit::{db_url, drop_db};
use proxiima_storage_pg::PgStorage;
use proxiima_storage_pg::test_fixtures::{
    add_member, create_core_db, create_group, fresh_pg_host_index,
};
use sqlx::PgPool;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn surfaces() -> OwnerSurfaces {
    OwnerSurfaces::for_registry(&proxiima_core::SpiiceRegistry::new().freeze_or_panic_for_tests())
}

fn note(key: &str) -> FactWriteCommand {
    FactWriteCommand {
        schema_id: SchemaId::new("core/test-fact-v1".to_string()),
        schema_version: SchemaVersion::new(1),
        handle: None,
        source_id: Some("src".to_owned()),
        ingest_key: Some(key.to_owned()),
        payload: Vec::new(),
        rendered_text: None,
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

async fn write(pg: &PgStorage, owner: OwnerId, key: &str) -> Result<Uuid, StorageError> {
    let permit = OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact);
    pg.ingest_fact_atomic(&permit, &note(key), None)
        .await
        .map(|written| written.memory_id.into_inner())
}

async fn erase(pg: &PgStorage, user: UserId) -> Result<OwnerEraseOutcome, StorageError> {
    let auth = EraseAuthorization::new_for_tests(OwnerEraseTarget::PersonalOwner {
        user_id: user,
        drop_event_id: "drop-1".into(),
    });
    pg.erase_personal_owner(&auth, user, &surfaces()).await
}

fn erased_memories(outcome: &OwnerEraseOutcome) -> u64 {
    match outcome {
        OwnerEraseOutcome::Completed { counts, .. } => counts.get("memories"),
        other => panic!("expected a completed erase, got {other:?}"),
    }
}

fn assert_removed_refusal(result: Result<Uuid, StorageError>) {
    match result {
        Err(StorageError::Refused {
            rule: StorageRule::OwnerRemoved,
            ..
        }) => {}
        other => panic!("expected the owner_removed refusal, got {other:?}"),
    }
}

async fn memories_of(pool: &PgPool, owner: OwnerId) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT count(*)::bigint FROM proxiima_core.memory WHERE owner_id = $1")
        .bind(owner.into_inner())
        .fetch_one(pool)
        .await
}

fn owner_fence(owner: OwnerId) -> String {
    format!("proxiima-owner-fence:{}", owner.into_inner())
}

/// Waits until `waiters` requests for the advisory lock under `label` queue
/// ungranted.
async fn wait_for_waiters(pool: &PgPool, label: &str, waiters: i64) -> TestResult {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "WITH k AS (SELECT hashtextextended($1, 0) AS key)
                 SELECT count(*)::bigint FROM pg_locks l CROSS JOIN k
                  WHERE l.locktype = 'advisory' AND NOT l.granted
                    AND l.classid::bigint = ((k.key >> 32) & 4294967295)
                    AND l.objid::bigint = (k.key & 4294967295)",
            )
            .bind(label)
            .fetch_one(pool)
            .await?;
            if waiting >= waiters {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    Ok(())
}

/// Each test's own store, dropped when it ends.
async fn with_store<F, Fut>(name: &str, test: F)
where
    F: FnOnce(PgStorage) -> Fut,
    Fut: std::future::Future<Output = TestResult>,
{
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_core_db(&db_name)
        .await
        .expect("PG required for tests");
    let result = async { test(PgStorage::connect_for_tests(db_url(&db_name)).await?).await }.await;
    let _ = drop_db(&db_name).await;
    result.unwrap_or_else(|err| panic!("{name}: {err}"));
}

#[tokio::test]
async fn an_erased_person_stays_removed_and_their_writes_are_refused() {
    with_store("removed person", |pg| async move {
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        write(&pg, owner, "before").await?;

        assert_eq!(erased_memories(&erase(&pg, user).await?), 1);
        assert_removed_refusal(write(&pg, owner, "after").await);
        assert_eq!(
            erased_memories(&erase(&pg, user).await?),
            0,
            "a second erase finds nothing"
        );

        let stranger = UserId::new(Uuid::now_v7());
        assert_eq!(
            erased_memories(&erase(&pg, stranger).await?),
            0,
            "a person the store never held erases to nothing"
        );
        assert_removed_refusal(write(&pg, OwnerId::from(stranger), "first").await);
        Ok(())
    })
    .await;
}

/// A person the store held, erased whole: removed, with the registry row kept.
async fn removed_person(pg: &PgStorage) -> Result<UserId, Box<dyn std::error::Error>> {
    let user = UserId::new(Uuid::now_v7());
    write(pg, OwnerId::from(user), "before").await?;
    assert_eq!(erased_memories(&erase(pg, user).await?), 1);
    Ok(user)
}

fn refusal(outcome: &OwnerEraseOutcome) -> Option<OwnerEraseRefusal> {
    match outcome {
        OwnerEraseOutcome::Refused { reason, .. } => Some(reason.clone()),
        _ => None,
    }
}

/// An erase of one source takes its owner's fence through the erase's own
/// entry, so a group-source request on a person an erase removed reads its
/// admission and is refused as a request on any person is, with its receipt.
#[tokio::test]
async fn a_group_source_erase_of_a_removed_person_is_refused_as_a_person() {
    with_store("group source of a removed person", |pg| async move {
        let group = OwnerId::from(removed_person(&pg).await?).as_group();
        let source = SourceId::new("src");
        let auth = EraseAuthorization::new_for_tests(OwnerEraseTarget::GroupSourceScope {
            group_id: group,
            source_id: source.clone(),
        });
        let outcome = pg
            .erase_group_source_scope(&auth, group, &source, &surfaces())
            .await?;
        assert_eq!(
            refusal(&outcome),
            Some(OwnerEraseRefusal::PersonalDropNotVerified),
            "{outcome:?}"
        );
        Ok(())
    })
    .await;
}

/// A personal-source request on a person an erase removed is refused when
/// the host does not verify the drop, and erases nothing left when it does.
#[tokio::test]
async fn a_personal_source_erase_of_a_removed_person_answers_its_drop_proof() {
    with_store("personal source of a removed person", |pg| async move {
        let user = removed_person(&pg).await?;
        let source = SourceId::new("src");
        let target = OwnerEraseTarget::PersonalSourceScope {
            user_id: user,
            source_id: source.clone(),
            drop_event_id: "drop-2".into(),
        };
        let unverified =
            EraseAuthorization::new_for_tests(target.clone()).with_drop_proof_for_tests(false);
        let outcome = pg
            .erase_personal_source_scope(&unverified, user, &source, &surfaces())
            .await?;
        assert_eq!(
            refusal(&outcome),
            Some(OwnerEraseRefusal::PersonalDropNotVerified),
            "{outcome:?}"
        );
        let verified = EraseAuthorization::new_for_tests(target);
        let outcome = pg
            .erase_personal_source_scope(&verified, user, &source, &surfaces())
            .await?;
        assert_eq!(erased_memories(&outcome), 0);
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn a_personal_erase_of_a_group_is_refused_and_a_persons_group_memory_stays() {
    with_store("group target", |pg| async move {
        let pool = pg.pool_for_tests().clone();
        let user = UserId::new(Uuid::now_v7());
        let group = GroupId::new(Uuid::now_v7());
        create_group(&pool, group).await?;
        add_member(&pool, group, user, Relation::Admin).await?;
        write(&pg, OwnerId::from(user), "own").await?;
        write(&pg, OwnerId::from(group), "shared").await?;

        let as_person = UserId::new(group.into_inner());
        let OwnerEraseOutcome::Refused { reason, .. } = erase(&pg, as_person).await? else {
            panic!("a personal erase of a group must be refused");
        };
        assert_eq!(reason, OwnerEraseRefusal::NotAPerson);

        assert_eq!(erased_memories(&erase(&pg, user).await?), 1);
        assert_eq!(
            memories_of(&pool, OwnerId::from(group)).await?,
            1,
            "the memory in the group's space stays"
        );
        Ok(())
    })
    .await;
}

/// The write holds the shared owner fence until a gate opens; the erase
/// queues behind it and erases what it wrote.
#[tokio::test]
async fn a_write_that_commits_before_the_erase_is_erased() {
    with_store("write first", |pg| async move {
        let pool = pg.pool_for_tests().clone();
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        write(&pg, owner, "held").await?;
        let gate = i64::from_le_bytes(Uuid::now_v7().as_bytes()[..8].try_into()?);
        let mut sql = SqlText::new(
            "CREATE FUNCTION public.test_removed_owner_gate() RETURNS trigger
             LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_advisory_xact_lock(",
        );
        sql.push_i64(gate);
        sql.push(
            "); RETURN NEW; END $$;
             CREATE TRIGGER test_removed_owner_gate AFTER INSERT ON proxiima_core.memory
             FOR EACH ROW EXECUTE FUNCTION public.test_removed_owner_gate();",
        );
        sqlx::raw_sql(sql).execute(&pool).await?;
        let mut holder = pool.acquire().await?;
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(gate)
            .execute(&mut *holder)
            .await?;

        let writer = {
            let pg = pg.clone();
            tokio::spawn(async move { write(&pg, owner, "racing").await })
        };
        // The gate key is a bigint, not a label: wait on it directly.
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory'
                       AND NOT granted
                       AND classid::bigint = (($1::bigint >> 32) & 4294967295)
                       AND objid::bigint = ($1::bigint & 4294967295))",
                )
                .bind(gate)
                .fetch_one(&pool)
                .await?;
                if waiting {
                    return Ok::<(), sqlx::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await??;
        let eraser = {
            let pg = pg.clone();
            tokio::spawn(async move { erase(&pg, user).await })
        };
        wait_for_waiters(&pool, &owner_fence(owner), 1).await?;
        sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(gate)
            .execute(&mut *holder)
            .await?;

        writer.await??;
        assert_eq!(erased_memories(&eraser.await??), 2);
        assert_eq!(memories_of(&pool, owner).await?, 0);
        Ok(())
    })
    .await;
}

/// A session holds the owner fence shared; the erase queues for it
/// exclusively and the write queues behind the erase, so the erase commits
/// first and the write meets the mark.
async fn erase_commits_first(pg: PgStorage, held_before: bool) -> TestResult {
    let pool = pg.pool_for_tests().clone();
    let user = UserId::new(Uuid::now_v7());
    let owner = OwnerId::from(user);
    if held_before {
        write(&pg, owner, "held").await?;
    }
    let label = owner_fence(owner);
    let mut holder = pool.acquire().await?;
    sqlx::query("SELECT pg_advisory_lock_shared(hashtextextended($1, 0))")
        .bind(&label)
        .execute(&mut *holder)
        .await?;
    let eraser = {
        let pg = pg.clone();
        tokio::spawn(async move { erase(&pg, user).await })
    };
    wait_for_waiters(&pool, &label, 1).await?;
    let writer = {
        let pg = pg.clone();
        tokio::spawn(async move { write(&pg, owner, "racing").await })
    };
    wait_for_waiters(&pool, &label, 2).await?;
    sqlx::query("SELECT pg_advisory_unlock_shared(hashtextextended($1, 0))")
        .bind(&label)
        .execute(&mut *holder)
        .await?;

    assert_eq!(
        erased_memories(&eraser.await??),
        u64::from(held_before),
        "the erase takes only what was there before it"
    );
    assert_removed_refusal(writer.await?);
    assert_eq!(memories_of(&pool, owner).await?, 0);
    Ok(())
}

#[tokio::test]
async fn a_write_queued_behind_the_erase_of_a_held_person_is_refused() {
    with_store("erase first", |pg| erase_commits_first(pg, true)).await;
}

#[tokio::test]
async fn a_first_write_racing_the_erase_of_a_person_never_held_is_refused() {
    with_store("never held", |pg| erase_commits_first(pg, false)).await;
}

/// A source cursor write holds the owner fence shared like every permit
/// write: one queued behind the erase is refused, and no cursor of the
/// removed person comes back.
#[tokio::test]
async fn a_cursor_write_queued_behind_the_erase_is_refused() {
    with_store("cursor behind the erase", |pg| async move {
        let pool = pg.pool_for_tests().clone();
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        write(&pg, owner, "held").await?;
        let label = owner_fence(owner);
        let mut holder = pool.acquire().await?;
        sqlx::query("SELECT pg_advisory_lock_shared(hashtextextended($1, 0))")
            .bind(&label)
            .execute(&mut *holder)
            .await?;
        let eraser = {
            let pg = pg.clone();
            tokio::spawn(async move { erase(&pg, user).await })
        };
        wait_for_waiters(&pool, &label, 1).await?;
        let cursor = {
            let pg = pg.clone();
            tokio::spawn(async move {
                pg.store_source_cursor(
                    &OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact),
                    "src",
                    &proxiima_core::Cursor::from_bytes(b"after".to_vec()),
                )
                .await
            })
        };
        wait_for_waiters(&pool, &label, 2).await?;
        sqlx::query("SELECT pg_advisory_unlock_shared(hashtextextended($1, 0))")
            .bind(&label)
            .execute(&mut *holder)
            .await?;

        assert_eq!(erased_memories(&eraser.await??), 1);
        match cursor.await? {
            Err(StorageError::Refused {
                rule: StorageRule::OwnerRemoved,
                ..
            }) => {}
            other => panic!("expected the owner_removed refusal, got {other:?}"),
        }
        let cursors: i64 = sqlx::query_scalar(
            "SELECT count(*)::bigint FROM proxiima_core.source_cursors WHERE owner_id = $1",
        )
        .bind(owner.into_inner())
        .fetch_one(&pool)
        .await?;
        assert_eq!(cursors, 0, "no cursor of the removed person remains");
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn a_removed_id_is_registered_as_no_kind_again() {
    with_store("group under a removed id", |pg| async move {
        let pool = pg.pool_for_tests().clone();
        let stranger = UserId::new(Uuid::now_v7());
        assert_eq!(erased_memories(&erase(&pg, stranger).await?), 0);
        match create_group(&pool, GroupId::new(stranger.into_inner())).await {
            Err(StorageError::Refused {
                rule: StorageRule::OwnerRemoved,
                ..
            }) => {}
            other => panic!("expected the owner_removed refusal, got {other:?}"),
        }
        Ok(())
    })
    .await;
}

/// A move into a person holds the destination's fence exclusively. One that
/// queued behind that person's erase is refused once the erase commits: the
/// erase's own acquisition is the only one that does not refuse a removed
/// owner.
#[tokio::test]
async fn a_move_into_a_person_queued_behind_their_erase_is_refused() {
    with_store("move into a removed person", |pg| async move {
        let pool = pg.pool_for_tests().clone();
        let from = OwnerId::from(UserId::new(Uuid::now_v7()));
        let user = UserId::new(Uuid::now_v7());
        let to = OwnerId::from(user);
        let fact = MemoryId::new(write(&pg, from, "moving").await?);
        let label = owner_fence(to);
        let mut holder = pool.acquire().await?;
        sqlx::query("SELECT pg_advisory_lock_shared(hashtextextended($1, 0))")
            .bind(&label)
            .execute(&mut *holder)
            .await?;
        let eraser = {
            let pg = pg.clone();
            tokio::spawn(async move { erase(&pg, user).await })
        };
        wait_for_waiters(&pool, &label, 1).await?;
        let mover = {
            let pg = pg.clone();
            tokio::spawn(async move {
                pg.transfer_to_owner(
                    &OwnerWritePermit::transfer_for_tests(from, MemoryKind::Fact, to),
                    EntityId::Memory(fact),
                    to,
                    pg.surfaces(),
                    &WriteSpaces::declined(),
                )
                .await
            })
        };
        wait_for_waiters(&pool, &label, 2).await?;
        sqlx::query("SELECT pg_advisory_unlock_shared(hashtextextended($1, 0))")
            .bind(&label)
            .execute(&mut *holder)
            .await?;

        assert_eq!(erased_memories(&eraser.await??), 0);
        match mover.await? {
            Err(StorageError::Refused {
                rule: StorageRule::OwnerRemoved,
                ..
            }) => {}
            other => panic!("expected the owner_removed refusal, got {other:?}"),
        }
        assert_eq!(memories_of(&pool, from).await?, 1, "the memory stays put");
        Ok(())
    })
    .await;
}

/// Waits until `blocked` backends of this test's database wait on a lock.
async fn wait_for_blocked(pool: &PgPool, blocked: i64) -> TestResult {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(DISTINCT l.pid)::bigint
                   FROM pg_locks l JOIN pg_stat_activity a USING (pid)
                  WHERE NOT l.granted AND a.datname = current_database()",
            )
            .fetch_one(pool)
            .await?;
            if waiting >= blocked {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    Ok(())
}

/// A group erase of an id nobody registered is admitted on that read. A move
/// of a group's series into that id's personal space registers it as a person
/// and commits while the erase waits; once the erase holds the id's fence it
/// reads the registration again and answers on it before it acts on anything
/// it found. The moved Fact stays, and so does the publish intent it holds
/// for a host vector index: a refused erase commits nothing.
#[tokio::test]
async fn an_erase_answers_on_a_registration_a_move_committed_while_it_waited() {
    let index = std::sync::Arc::new(InMemoryVectorIndex::default());
    let (pg, _database) = fresh_pg_host_index("move_registers_the_erased_id", index).await;
    let result: TestResult = async {
        let pool = pg.pool_for_tests().clone();
        let user = UserId::new(Uuid::now_v7());
        let person = OwnerId::from(user);
        let group = GroupId::new(Uuid::now_v7());
        create_group(&pool, group).await?;
        let fact = write(&pg, OwnerId::from(group), "shared").await?;
        // Raw INSERT on purpose: an active write-ahead publish intent, which
        // only a host index publication writes.
        let intent: i64 = 7;
        sqlx::query(
            "INSERT INTO proxiima_core.vector_index_debt
                 (entity_id, model_id, dim, owner_id, op, generation)
             VALUES ($1, 'published', 384, $2, 'delete', $3)",
        )
        .bind(fact)
        .bind(group.into_inner())
        .bind(intent)
        .execute(&pool)
        .await?;
        let label = owner_fence(person);
        let mut holder = pool.acquire().await?;
        sqlx::query("SELECT pg_advisory_lock_shared(hashtextextended($1, 0))")
            .bind(&label)
            .execute(&mut *holder)
            .await?;
        let mover = {
            let pg = pg.clone();
            tokio::spawn(async move {
                pg.move_group_to_personal(
                    &GroupMovePermit::for_tests(group, user),
                    pg.surfaces(),
                    &WriteSpaces::declined(),
                    &|_| Ok(()),
                )
                .await
            })
        };
        wait_for_waiters(&pool, &label, 1).await?;
        let eraser = {
            let pg = pg.clone();
            tokio::spawn(async move {
                let as_group = GroupId::new(user.into_inner());
                let auth = EraseAuthorization::new_for_tests(OwnerEraseTarget::GroupOwner {
                    group_id: as_group,
                });
                pg.erase_group_owner(&auth, as_group, &surfaces()).await
            })
        };
        wait_for_blocked(&pool, 2).await?;
        sqlx::query("SELECT pg_advisory_unlock_shared(hashtextextended($1, 0))")
            .bind(&label)
            .execute(&mut *holder)
            .await?;

        assert_eq!(mover.await??.moved, 1);
        let OwnerEraseOutcome::Refused { reason, .. } = eraser.await?? else {
            panic!("the erase answers on the person the move registered");
        };
        assert_eq!(reason, OwnerEraseRefusal::PersonalDropNotVerified);
        assert_eq!(memories_of(&pool, person).await?, 1, "the moved Fact stays");
        let generation: i64 = sqlx::query_scalar(
            "SELECT generation FROM proxiima_core.vector_index_debt WHERE entity_id = $1",
        )
        .bind(fact)
        .fetch_one(&pool)
        .await?;
        assert_eq!(
            generation, intent,
            "the refused erase left the intent alone"
        );
        Ok(())
    }
    .await;
    result.unwrap_or_else(|err| panic!("move registers the erased id: {err}"));
}
