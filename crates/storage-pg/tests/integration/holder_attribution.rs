//! Whom a live memory counts against, and how a holder's cap meets departures,
//! account changes and concurrent writes (`Proxiima.HolderCaps`).

use std::sync::Arc;

use proxiima_core::owner_inverse::{EraseAuthorization, OwnerEraseTarget, OwnerSurfaces};
use proxiima_core::storage_ports::{
    MemoryAuthoringPort, OwnerInversePort, OwnerTransferPort, OwnerWritePermit,
};
use proxiima_core::{
    EntityId, GroupId, MemoryId, MemoryKind, OwnerId, Relation, SpiiceRegistry, StorageError,
    StorageRule, UserId, WriteSpaces,
};
use proxiima_pg_testkit::DbGuard;
use proxiima_storage_pg::access::fences::lock_owner_fence_shared_tx;
use proxiima_storage_pg::access::owner_registry::ensure_owner_row;
use proxiima_storage_pg::test_fixtures::fresh_pg;
use proxiima_storage_pg::verbs::forget::{MemoryColdStore, erase_memory_series};
use proxiima_storage_pg::{
    HolderCap, PgHostStateEraseContext, PgStorage, add_group_member, bootstrap_group_admin,
    commit_with_holder_caps, core_pg_sidecars, empty_group, holder_holdings, holder_of, map_err,
    move_group, remove_group_member, replace_group_member_relation, set_group_account,
    set_holder_cap,
};
use sqlx::{PgConnection, Postgres, Transaction};
use uuid::Uuid;

use crate::holder_cap::{
    TestResult, assert_counters_equal_recount, completed_upload, platform_tx, wait_for_lock_waiters,
};

async fn fixture() -> (PgStorage, DbGuard) {
    let (pg, guard) = fresh_pg("holder").await;
    (pg.with_cold(Arc::new(MemoryColdStore)), guard)
}

fn surfaces() -> OwnerSurfaces {
    OwnerSurfaces::for_registry(&SpiiceRegistry::new().freeze_or_panic_for_tests())
}

async fn person(pg: &PgStorage) -> TestResult<OwnerId> {
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let mut conn = pg.pool_for_tests().acquire().await?;
    ensure_owner_row(&mut conn, &owner).await?;
    Ok(owner)
}

/// A group whose first admin is `admin`, named as its account.
async fn group_with_account(pg: &PgStorage, admin: OwnerId) -> TestResult<GroupId> {
    let group = group_without_account(pg, admin).await?;
    let mut tx = platform_tx(pg).await?;
    set_group_account(&mut tx, group, Some(admin)).await?;
    tx.commit().await?;
    Ok(group)
}

async fn group_without_account(pg: &PgStorage, admin: OwnerId) -> TestResult<GroupId> {
    let group = GroupId::new(Uuid::now_v7());
    let mut tx = platform_tx(pg).await?;
    bootstrap_group_admin(&mut tx, group, UserId::new(admin.into_inner())).await?;
    tx.commit().await?;
    Ok(group)
}

fn space(group: GroupId) -> OwnerId {
    OwnerId::from(group)
}

async fn join(pg: &PgStorage, group: GroupId, member: OwnerId, relation: Relation) -> TestResult {
    let mut tx = platform_tx(pg).await?;
    add_group_member(&mut tx, group, member, relation).await?;
    tx.commit().await?;
    Ok(())
}

async fn leave(pg: &PgStorage, group: GroupId, member: OwnerId) -> Result<(), StorageError> {
    let mut tx = platform_tx(pg).await?;
    remove_group_member(&mut tx, group, member).await?;
    tx.commit().await.map_err(map_err)
}

async fn name_account(
    pg: &PgStorage,
    group: GroupId,
    account: OwnerId,
) -> Result<(), StorageError> {
    let mut tx = platform_tx(pg).await?;
    set_group_account(&mut tx, group, Some(account)).await?;
    tx.commit().await.map_err(map_err)
}

async fn cap(pg: &PgStorage, holder: OwnerId, memories: u64) -> TestResult {
    set_holder_cap(
        &pg.platform_scope_for_host(),
        holder,
        HolderCap {
            memories: Some(memories),
            cited_bytes: Some(1 << 40),
        },
    )
    .await?;
    Ok(())
}

/// Raw INSERT on purpose: the write path attests its own writer, and these
/// tests name the writer of each version. A new series in `space`, or a new
/// version of `revises`, whose version `writer` wrote.
async fn insert_version(
    conn: &mut PgConnection,
    space: OwnerId,
    writer: Uuid,
    revises: Option<Uuid>,
    blob: Option<Uuid>,
) -> sqlx::Result<Uuid> {
    let t = proxiima_core::new_memory_uuid(1);
    let handle = revises.unwrap_or(t);
    if revises.is_none() {
        sqlx::query(
            "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
             VALUES ($1, 'fact', 'core/test-fact-v1', $2, $1)",
        )
        .bind(handle)
        .bind(space.into_inner())
        .execute(&mut *conn)
        .await?;
    }
    sqlx::query(
        "INSERT INTO proxiima_core.memory
             (handle, t, kind, owner_id, schema_id, occurred_at, \"by\", via, blob_id)
         VALUES ($1, $2, 'fact', $3, 'core/test-fact-v1', now(), $4, NULL, $5)",
    )
    .bind(handle)
    .bind(t)
    .bind(space.into_inner())
    .bind(writer)
    .bind(blob)
    .execute(&mut *conn)
    .await?;
    if revises.is_some() {
        sqlx::query("UPDATE proxiima_core.memory_head SET t = $2 WHERE handle = $1")
            .bind(handle)
            .bind(t)
            .execute(&mut *conn)
            .await?;
    }
    Ok(t)
}

/// One committed version, checked against the caps as the engine commits.
async fn write_version(
    pg: &PgStorage,
    space: OwnerId,
    writer: Uuid,
    revises: Option<Uuid>,
    blob: Option<Uuid>,
) -> Result<Uuid, StorageError> {
    let mut tx = pg.pool_for_tests().begin().await.map_err(map_err)?;
    let t = insert_version(&mut tx, space, writer, revises, blob)
        .await
        .map_err(map_err)?;
    commit_with_holder_caps(tx).await?;
    Ok(t)
}

async fn write(pg: &PgStorage, space: OwnerId, writer: OwnerId) -> Result<Uuid, StorageError> {
    write_version(pg, space, writer.into_inner(), None, None).await
}

/// A write held open past its commit-time reconcile: it holds what a writer
/// holds at commit until `commit_with_holder_caps`.
async fn reconciled_write(
    pg: &PgStorage,
    space: OwnerId,
    writer: Uuid,
) -> TestResult<Transaction<'static, Postgres>> {
    let mut tx = pg.pool_for_tests().begin().await?;
    insert_version(&mut tx, space, writer, None, None).await?;
    sqlx::query("SET CONSTRAINTS ALL IMMEDIATE")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

async fn held(pg: &PgStorage, holder: OwnerId) -> TestResult<u64> {
    let rows = holder_holdings(&pg.platform_scope_for_host(), &[holder]).await?;
    Ok(rows[0].1.memories)
}

async fn holder(pg: &PgStorage, space: OwnerId, writer: Uuid) -> TestResult<Option<OwnerId>> {
    let mut tx = platform_tx(pg).await?;
    let answer = holder_of(&mut tx, space, writer).await?;
    tx.rollback().await?;
    Ok(answer)
}

fn refused_rule(result: Result<impl std::fmt::Debug, StorageError>) -> StorageRule {
    match result {
        Err(StorageError::Refused { rule, .. }) => rule,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// Every memory row as (t, writer, space), to show a membership change
/// rewrote none.
async fn memory_rows(pg: &PgStorage) -> TestResult<Vec<(Uuid, Uuid, Uuid)>> {
    Ok(
        sqlx::query_as("SELECT t, \"by\", owner_id FROM proxiima_core.memory ORDER BY t")
            .fetch_all(pg.pool_for_tests())
            .await?,
    )
}

#[tokio::test]
async fn a_holder_holds_their_space_and_groups_together_and_is_refused_in_each() -> TestResult {
    let (pg, _guard) = fixture().await;
    let a = person(&pg).await?;
    let (r1, r2) = (person(&pg).await?, person(&pg).await?);
    let (t1, t2) = (
        group_with_account(&pg, r1).await?,
        group_with_account(&pg, r2).await?,
    );
    join(&pg, t1, a, Relation::Editor).await?;
    join(&pg, t2, a, Relation::Editor).await?;
    for at in [a, space(t1), space(t2)] {
        write(&pg, at, a).await?;
    }
    assert_eq!(held(&pg, a).await?, 3);

    cap(&pg, a, 3).await?;
    for at in [a, space(t1), space(t2)] {
        assert_eq!(
            refused_rule(write(&pg, at, a).await),
            StorageRule::HolderCapMemories
        );
    }
    assert_eq!(held(&pg, a).await?, 3);
    assert_counters_equal_recount(&pg, &[a, r1, r2], "three refusals").await?;
    Ok(())
}

#[tokio::test]
async fn a_departure_moves_the_count_to_the_account_and_a_rejoin_moves_it_back() -> TestResult {
    let (pg, _guard) = fixture().await;
    let (r, b) = (person(&pg).await?, person(&pg).await?);
    let t = group_with_account(&pg, r).await?;
    join(&pg, t, b, Relation::Editor).await?;
    let first = write(&pg, space(t), b).await?;
    write(&pg, space(t), b).await?;
    cap(&pg, r, 100).await?;
    cap(&pg, b, 100).await?;
    let rows = memory_rows(&pg).await?;
    assert_eq!((held(&pg, r).await?, held(&pg, b).await?), (0, 2));

    leave(&pg, t, b).await?;
    assert_eq!((held(&pg, r).await?, held(&pg, b).await?), (2, 0));
    assert_eq!(
        memory_rows(&pg).await?,
        rows,
        "a departure rewrites no memory"
    );
    assert_counters_equal_recount(&pg, &[r, b], "a departure").await?;

    join(&pg, t, b, Relation::Viewer).await?;
    assert_eq!((held(&pg, r).await?, held(&pg, b).await?), (0, 2));
    assert_eq!(memory_rows(&pg).await?, rows, "a rejoin rewrites no memory");
    assert_counters_equal_recount(&pg, &[r, b], "a rejoin").await?;

    // A departure that puts the account over its cap refuses its next adding
    // write, and no forget.
    cap(&pg, r, 1).await?;
    leave(&pg, t, b).await?;
    assert_eq!(held(&pg, r).await?, 2);
    assert_eq!(
        refused_rule(write(&pg, r, r).await),
        StorageRule::HolderCapMemories
    );
    MemoryAuthoringPort::forget_memory(
        &pg,
        &OwnerWritePermit::new_for_tests(space(t), MemoryKind::Fact),
        MemoryId::new(first),
    )
    .await?;
    assert_eq!(held(&pg, r).await?, 1);
    assert_counters_equal_recount(&pg, &[r, b], "a forget over the cap").await?;
    Ok(())
}

#[tokio::test]
async fn a_writer_without_a_role_counts_against_the_account_and_a_space_against_its_person()
-> TestResult {
    let (pg, _guard) = fixture().await;
    let (account, admin) = (person(&pg).await?, person(&pg).await?);
    let group = group_with_account(&pg, account).await?;
    let writing_group = group_without_account(&pg, admin).await?;
    let unregistered = Uuid::now_v7();
    cap(&pg, account, 100).await?;

    write_version(&pg, space(group), writing_group.into_inner(), None, None).await?;
    write_version(&pg, space(group), unregistered, None, None).await?;
    assert_eq!(held(&pg, account).await?, 2);
    for writer in [writing_group.into_inner(), unregistered] {
        assert_eq!(holder(&pg, space(group), writer).await?, Some(account));
    }

    // A person's own space counts against that person, whoever wrote.
    let (owner, visitor) = (person(&pg).await?, person(&pg).await?);
    write(&pg, owner, visitor).await?;
    assert_eq!((held(&pg, owner).await?, held(&pg, visitor).await?), (1, 0));
    assert_eq!(holder(&pg, owner, visitor.into_inner()).await?, Some(owner));

    // A group with no account counts such a write against nobody.
    let unnamed = group_without_account(&pg, admin).await?;
    write_version(&pg, space(unnamed), unregistered, None, None).await?;
    assert_eq!(holder(&pg, space(unnamed), unregistered).await?, None);
    assert_eq!((held(&pg, admin).await?, held(&pg, account).await?), (0, 2));
    assert_counters_equal_recount(
        &pg,
        &[account, admin, owner, visitor],
        "writes without a role",
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn the_accounts_admin_row_stays_until_another_account_is_named() -> TestResult {
    let (pg, _guard) = fixture().await;
    let (r, s, v) = (person(&pg).await?, person(&pg).await?, person(&pg).await?);
    let t = group_with_account(&pg, r).await?;
    write(&pg, space(t), r).await?;
    write_version(&pg, space(t), Uuid::now_v7(), None, None).await?;
    cap(&pg, r, 100).await?;

    // A second admin changes no holder.
    join(&pg, t, s, Relation::Admin).await?;
    join(&pg, t, v, Relation::Editor).await?;
    assert_eq!((held(&pg, r).await?, held(&pg, s).await?), (2, 0));

    // Ending or lowering the account's admin row, and naming a person who is
    // no direct admin, are refused by name.
    assert_eq!(
        refused_rule(leave(&pg, t, r).await),
        StorageRule::GroupAccountAdmin
    );
    let mut tx = platform_tx(&pg).await?;
    let lowered =
        replace_group_member_relation(&mut tx, t, r, Relation::Admin, Relation::Editor).await;
    tx.rollback().await?;
    assert_eq!(refused_rule(lowered), StorageRule::GroupAccountAdmin);
    assert_eq!(
        refused_rule(name_account(&pg, t, v).await),
        StorageRule::GroupAccountAdmin
    );

    // Named another account, the old one's row goes, and every unattributed
    // memory counts against the new one.
    name_account(&pg, t, s).await?;
    leave(&pg, t, r).await?;
    assert_eq!((held(&pg, r).await?, held(&pg, s).await?), (0, 2));
    assert_counters_equal_recount(&pg, &[r, s, v], "an account change").await?;
    Ok(())
}

/// Which of two concurrent transactions reaches its commit first.
#[derive(Debug, Clone, Copy)]
enum First {
    Write,
    Attribution,
}

#[tokio::test]
async fn a_departure_and_a_write_in_either_order_admit_no_write_both_serial_orders_refuse()
-> TestResult {
    for first in [First::Write, First::Attribution] {
        let (pg, _guard) = fixture().await;
        let (r, w) = (person(&pg).await?, person(&pg).await?);
        let t = group_with_account(&pg, r).await?;
        join(&pg, t, w, Relation::Editor).await?;
        write(&pg, space(t), w).await?;
        // The writer and the account are each at their cap.
        cap(&pg, w, 1).await?;
        cap(&pg, r, 0).await?;

        let departure = |pg: PgStorage| async move { leave(&pg, t, w).await };
        let outcome = match first {
            First::Write => {
                let tx = reconciled_write(&pg, space(t), w.into_inner()).await?;
                let leaving = tokio::spawn(departure(pg.clone()));
                wait_for_lock_waiters(&pg, 1).await?;
                let outcome = commit_with_holder_caps(tx).await;
                leaving.await??;
                outcome
            }
            First::Attribution => {
                let mut leaving = platform_tx(&pg).await?;
                remove_group_member(&mut leaving, t, w).await?;
                let mut tx = pg.pool_for_tests().begin().await?;
                insert_version(&mut tx, space(t), w.into_inner(), None, None).await?;
                let writing = tokio::spawn(commit_with_holder_caps(tx));
                wait_for_lock_waiters(&pg, 1).await?;
                leaving.commit().await?;
                writing.await?
            }
        };
        assert_eq!(
            refused_rule(outcome),
            StorageRule::HolderCapMemories,
            "{first:?}"
        );
        assert_eq!((held(&pg, w).await?, held(&pg, r).await?), (0, 1));
        assert_counters_equal_recount(&pg, &[r, w], "a departure beside a write").await?;
    }
    Ok(())
}

#[tokio::test]
async fn an_account_change_and_a_write_in_either_order_admit_no_write_both_serial_orders_refuse()
-> TestResult {
    for first in [First::Write, First::Attribution] {
        let (pg, _guard) = fixture().await;
        let (old, new) = (person(&pg).await?, person(&pg).await?);
        let t = group_with_account(&pg, old).await?;
        join(&pg, t, new, Relation::Admin).await?;
        let stranger = Uuid::now_v7();
        cap(&pg, old, 0).await?;
        cap(&pg, new, 0).await?;

        let outcome = match first {
            First::Write => {
                let tx = reconciled_write(&pg, space(t), stranger).await?;
                let naming = tokio::spawn({
                    let pg = pg.clone();
                    async move { name_account(&pg, t, new).await }
                });
                wait_for_lock_waiters(&pg, 1).await?;
                let outcome = commit_with_holder_caps(tx).await;
                naming.await??;
                outcome
            }
            First::Attribution => {
                let mut naming = platform_tx(&pg).await?;
                set_group_account(&mut naming, t, Some(new)).await?;
                let mut tx = pg.pool_for_tests().begin().await?;
                insert_version(&mut tx, space(t), stranger, None, None).await?;
                let writing = tokio::spawn(commit_with_holder_caps(tx));
                wait_for_lock_waiters(&pg, 1).await?;
                naming.commit().await?;
                writing.await?
            }
        };
        assert_eq!(
            refused_rule(outcome),
            StorageRule::HolderCapMemories,
            "{first:?}"
        );
        assert_eq!((held(&pg, old).await?, held(&pg, new).await?), (0, 0));
        assert_counters_equal_recount(&pg, &[old, new], "an account change beside a write").await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_first_cap_beside_a_write_on_an_uncapped_store_counts_it_in_either_order() -> TestResult {
    for first in [First::Write, First::Attribution] {
        let (pg, _guard) = fixture().await;
        let (r, a) = (person(&pg).await?, person(&pg).await?);
        let t = group_with_account(&pg, r).await?;
        join(&pg, t, a, Relation::Editor).await?;
        write(&pg, space(t), a).await?;
        write(&pg, a, a).await?;

        match first {
            First::Write => {
                let tx = reconciled_write(&pg, space(t), a.into_inner()).await?;
                let scope = pg.platform_scope_for_host();
                let capping = tokio::spawn(async move {
                    let cap = HolderCap {
                        memories: Some(10),
                        cited_bytes: None,
                    };
                    set_holder_cap(&scope, a, cap).await
                });
                wait_for_lock_waiters(&pg, 1).await?;
                commit_with_holder_caps(tx).await?;
                capping.await??;
            }
            First::Attribution => {
                let mut capping = platform_tx(&pg).await?;
                sqlx::query("SELECT proxiima_core.set_holder_cap($1, 10, NULL)")
                    .bind(a.into_inner())
                    .execute(&mut *capping)
                    .await?;
                let mut tx = pg.pool_for_tests().begin().await?;
                insert_version(&mut tx, space(t), a.into_inner(), None, None).await?;
                let writing = tokio::spawn(commit_with_holder_caps(tx));
                wait_for_lock_waiters(&pg, 1).await?;
                capping.commit().await?;
                writing.await??;
            }
        }
        assert_eq!(held(&pg, a).await?, 3, "{first:?}");
        assert_counters_equal_recount(&pg, &[r, a], "a first cap beside a write").await?;
    }
    Ok(())
}

#[tokio::test]
async fn two_writes_of_one_holder_in_two_spaces_at_the_cap_commit_one() -> TestResult {
    let (pg, _guard) = fixture().await;
    let (r, a) = (person(&pg).await?, person(&pg).await?);
    let t = group_with_account(&pg, r).await?;
    join(&pg, t, a, Relation::Editor).await?;
    write(&pg, a, a).await?;
    cap(&pg, a, 2).await?;

    let mut own = pg.pool_for_tests().begin().await?;
    insert_version(&mut own, a, a.into_inner(), None, None).await?;
    let mut shared = pg.pool_for_tests().begin().await?;
    insert_version(&mut shared, space(t), a.into_inner(), None, None).await?;
    let (one, two) = tokio::join!(
        commit_with_holder_caps(own),
        commit_with_holder_caps(shared)
    );
    let refused: Vec<StorageRule> = [one, two]
        .into_iter()
        .filter_map(Result::err)
        .map(|error| refused_rule(Err::<(), _>(error)))
        .collect();
    assert_eq!(refused, [StorageRule::HolderCapMemories]);
    assert_eq!(held(&pg, a).await?, 2);
    assert_counters_equal_recount(&pg, &[r, a], "two writes at the cap").await?;
    Ok(())
}

#[tokio::test]
async fn revisions_departures_and_every_path_leave_counters_at_a_recount() -> TestResult {
    let (pg, _guard) = fixture().await;
    let (account, writer, reviser) = (person(&pg).await?, person(&pg).await?, person(&pg).await?);
    let (gone1, gone2, elsewhere) = (person(&pg).await?, person(&pg).await?, person(&pg).await?);
    let group = group_with_account(&pg, account).await?;
    for member in [writer, reviser, gone1, gone2] {
        join(&pg, group, member, Relation::Editor).await?;
    }
    for holder in [account, writer, reviser, gone1, gone2, elsewhere] {
        cap(&pg, holder, 100).await?;
    }
    let everyone = [account, writer, reviser, gone1, gone2, elsewhere];

    // Two writers who cite one file, then leave: the account is charged for
    // each of them.
    let file = completed_upload(&pg, space(group), 60).await?;
    write_version(&pg, space(group), gone1.into_inner(), None, Some(file)).await?;
    write_version(&pg, space(group), gone2.into_inner(), None, Some(file)).await?;
    leave(&pg, group, gone1).await?;
    leave(&pg, group, gone2).await?;
    let charged: (i64, String) =
        sqlx::query_as("SELECT memories, cited_bytes::text FROM proxiima_core.holder_held($1)")
            .bind(account.into_inner())
            .fetch_one(&mut *platform_tx(&pg).await?)
            .await?;
    assert_eq!(charged, (2, "120".to_owned()));
    assert_counters_equal_recount(&pg, &everyone, "two departed writers of one file").await?;

    // A revision by another member moves the series to the reviser, and a
    // revision that cites another file moves the citation.
    let series = write(&pg, space(group), writer).await?;
    write_version(&pg, space(group), reviser.into_inner(), Some(series), None).await?;
    assert_eq!(
        (held(&pg, writer).await?, held(&pg, reviser).await?),
        (0, 1)
    );
    let cited = write_version(&pg, space(group), writer.into_inner(), None, Some(file)).await?;
    let other = completed_upload(&pg, space(group), 25).await?;
    let revision = write_version(
        &pg,
        space(group),
        reviser.into_inner(),
        Some(cited),
        Some(other),
    )
    .await?;
    assert_counters_equal_recount(&pg, &everyone, "revisions").await?;

    // Forget, restore, erase and transfer.
    let permit = OwnerWritePermit::new_for_tests(space(group), MemoryKind::Fact);
    MemoryAuthoringPort::forget_memory(&pg, &permit, MemoryId::new(revision)).await?;
    assert_counters_equal_recount(&pg, &everyone, "a forget").await?;
    MemoryAuthoringPort::restore_memory(
        &pg,
        &permit,
        MemoryId::new(revision),
        &WriteSpaces::declined(),
    )
    .await?;
    assert_counters_equal_recount(&pg, &everyone, "a restore").await?;
    let erased = write(&pg, space(group), writer).await?;
    let mut tx = pg.pool_for_tests().begin().await?;
    erase_memory_series(
        &mut tx,
        &core_pg_sidecars(),
        &PgHostStateEraseContext::for_surfaces_for_tests(surfaces())?,
        &space(group),
        &[erased],
    )
    .await?;
    commit_with_holder_caps(tx).await?;
    assert_counters_equal_recount(&pg, &everyone, "an erase").await?;
    let moving = write(&pg, space(group), reviser).await?;
    let moved = pg
        .transfer_to_owner(
            &OwnerWritePermit::transfer_for_tests(space(group), MemoryKind::Fact, elsewhere),
            EntityId::Memory(MemoryId::new(moving)),
            elsewhere,
            &surfaces(),
            &WriteSpaces::declined(),
        )
        .await?;
    assert!(moved);
    assert_eq!(
        held(&pg, elsewhere).await?,
        1,
        "a moved series counts in its new space"
    );
    assert_counters_equal_recount(&pg, &everyone, "a transfer").await?;
    Ok(())
}

/// The rows the scans of `relation` in an analyzed JSON plan returned or
/// filtered away, over all their loops.
fn rows_visited(node: &serde_json::Value, relation: &str) -> f64 {
    let number = |key: &str| {
        node.get(key)
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(0.0)
    };
    let own = if node
        .get("Relation Name")
        .and_then(serde_json::Value::as_str)
        == Some(relation)
    {
        (number("Actual Rows")
            + number("Rows Removed by Filter")
            + number("Rows Removed by Index Recheck"))
            * number("Actual Loops")
    } else {
        0.0
    };
    own + node
        .get("Plans")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .map(|child| rows_visited(child, relation))
        .sum::<f64>()
}

/// Every (node type, relation) of a JSON plan.
fn plan_scans(node: &serde_json::Value, scans: &mut Vec<(String, String)>) {
    if let (Some(kind), Some(relation)) = (
        node.get("Node Type").and_then(serde_json::Value::as_str),
        node.get("Relation Name")
            .and_then(serde_json::Value::as_str),
    ) {
        scans.push((kind.to_owned(), relation.to_owned()));
    }
    for child in node
        .get("Plans")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
    {
        plan_scans(child, scans);
    }
}

#[tokio::test]
async fn the_check_reads_index_ranges_however_many_writers_departed() -> TestResult {
    let (pg, _guard) = fixture().await;
    let r = person(&pg).await?;
    let t = group_with_account(&pg, r).await?;
    for _ in 0..9 {
        let member = person(&pg).await?;
        join(&pg, t, member, Relation::Editor).await?;
        write(&pg, space(t), member).await?;
    }
    // 5,000 writers no longer in the group, one memory each.
    sqlx::query(
        "WITH heads AS (
             INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
             SELECT u, 'fact', 'core/test-fact-v1', $1, u
               FROM (SELECT uuidv7() AS u FROM generate_series(1, 5000)) g
             RETURNING handle, t)
         INSERT INTO proxiima_core.memory
             (handle, t, kind, owner_id, schema_id, occurred_at, \"by\")
         SELECT handle, t, 'fact', $1, 'core/test-fact-v1', now(), uuidv7() FROM heads",
    )
    .bind(space(t).into_inner())
    .execute(pg.pool_for_tests())
    .await?;
    // And 2,000 other people, each with a memory in their own space.
    sqlx::query(
        "WITH spaces AS (
             INSERT INTO proxiima_core.owners (owner_id, kind)
             SELECT uuidv7(), 'personal' FROM generate_series(1, 2000)
             RETURNING owner_id),
         heads AS (
             INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
             SELECT u, 'fact', 'core/test-fact-v1', owner_id, u
               FROM (SELECT owner_id, uuidv7() AS u FROM spaces) s
             RETURNING handle, t, owner_id)
         INSERT INTO proxiima_core.memory
             (handle, t, kind, owner_id, schema_id, occurred_at, \"by\")
         SELECT handle, t, 'fact', owner_id, 'core/test-fact-v1', now(), owner_id FROM heads",
    )
    .execute(pg.pool_for_tests())
    .await?;
    cap(&pg, r, 10_000).await?;
    sqlx::query("ANALYZE").execute(pg.pool_for_tests()).await?;

    let mut tx = platform_tx(&pg).await?;
    let (plan,): (serde_json::Value,) = sqlx::query_as(
        "EXPLAIN (ANALYZE, FORMAT JSON) SELECT * FROM proxiima_core.holder_held($1)",
    )
    .bind(r.into_inner())
    .fetch_one(&mut *tx)
    .await?;
    tx.rollback().await?;
    let mut scans = Vec::new();
    plan_scans(&plan[0]["Plan"], &mut scans);
    for (kind, relation) in &scans {
        if relation == "holder_count" || relation == "holder_space_count" {
            assert_ne!(kind, "Seq Scan", "{scans:?}");
        }
    }
    let ranges = |relation: &str| scans.iter().filter(|(_, r)| r == relation).count();
    // The own space and each group of the account read their totals; the
    // holder's own counters and the account's members read the pairs.
    assert_eq!(ranges("holder_space_count"), 2, "{scans:?}");
    assert_eq!(ranges("holder_count"), 2, "{scans:?}");
    // An index range bounded by the group alone, filtered afterwards, would
    // visit the 5,000 departed pairs: the ranges visit the members' rows only.
    let visited = rows_visited(&plan[0]["Plan"], "holder_count");
    assert!(
        visited <= 20.0,
        "{visited} holder_count rows visited: {plan}"
    );
    assert_eq!(held(&pg, r).await?, 5_000);
    assert_counters_equal_recount(&pg, &[r], "5,000 departed writers").await?;
    Ok(())
}

#[tokio::test]
async fn an_uncapped_store_writes_no_counter_and_still_answers_holdings() -> TestResult {
    let (pg, _guard) = fixture().await;
    let (r, a) = (person(&pg).await?, person(&pg).await?);
    let t = group_with_account(&pg, r).await?;
    join(&pg, t, a, Relation::Editor).await?;
    write(&pg, a, a).await?;
    write(&pg, space(t), a).await?;
    write_version(&pg, space(t), Uuid::now_v7(), None, None).await?;
    let counters: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM proxiima_core.holder_count)
              + (SELECT count(*) FROM proxiima_core.holder_space_count)
              + (SELECT count(*) FROM proxiima_core.holder_series)
              + (SELECT count(*) FROM proxiima_core.holder_blob)",
    )
    .fetch_one(&mut *platform_tx(&pg).await?)
    .await?;
    assert_eq!(counters, 0);
    assert_eq!((held(&pg, a).await?, held(&pg, r).await?), (2, 1));
    Ok(())
}

/// What moves an attribution between two holders.
#[derive(Debug, Clone, Copy)]
enum Move {
    /// The group names another account.
    Handoff,
    /// A writer with a role leaves the group.
    Departure,
}

#[tokio::test]
async fn a_move_between_two_holders_beside_a_write_for_both_admits_no_write_both_serial_orders_refuse()
-> TestResult {
    for kind in [Move::Handoff, Move::Departure] {
        for first in [First::Write, First::Attribution] {
            let (pg, _guard) = fixture().await;
            // `from` holds one memory of the group, `to` holds nothing; each is
            // capped at one. The move hands that memory from `from` to `to`.
            let (from, to) = (person(&pg).await?, person(&pg).await?);
            let group = match kind {
                Move::Handoff => {
                    let group = group_with_account(&pg, from).await?;
                    join(&pg, group, to, Relation::Admin).await?;
                    write_version(&pg, space(group), Uuid::now_v7(), None, None).await?;
                    group
                }
                Move::Departure => {
                    let group = group_with_account(&pg, to).await?;
                    join(&pg, group, from, Relation::Editor).await?;
                    write(&pg, space(group), from).await?;
                    group
                }
            };
            cap(&pg, from, 1).await?;
            cap(&pg, to, 1).await?;
            let moving = |pg: PgStorage| async move {
                let mut tx = platform_tx(&pg).await?;
                match kind {
                    Move::Handoff => set_group_account(&mut tx, group, Some(to)).await?,
                    Move::Departure => remove_group_member(&mut tx, group, from).await?,
                }
                Ok::<_, StorageError>(tx)
            };

            // One unit adds a memory in each holder's own space: before the
            // move `from` ends at two, after it `to` does.
            let mut unit = pg.pool_for_tests().begin().await?;
            insert_version(&mut unit, from, from.into_inner(), None, None).await?;
            insert_version(&mut unit, to, to.into_inner(), None, None).await?;
            let outcome = match first {
                First::Write => {
                    sqlx::query("SET CONSTRAINTS ALL IMMEDIATE")
                        .execute(&mut *unit)
                        .await?;
                    moving(pg.clone()).await?.commit().await?;
                    commit_with_holder_caps(unit).await
                }
                First::Attribution => {
                    let moved = moving(pg.clone()).await?;
                    let writing = tokio::spawn(commit_with_holder_caps(unit));
                    wait_for_lock_waiters(&pg, 1).await?;
                    moved.commit().await?;
                    writing.await?
                }
            };
            assert_eq!(
                refused_rule(outcome),
                StorageRule::HolderCapMemories,
                "{kind:?} {first:?}"
            );
            assert_eq!(
                (held(&pg, from).await?, held(&pg, to).await?),
                (0, 1),
                "{kind:?} {first:?}"
            );
            assert_counters_equal_recount(&pg, &[from, to], "a move beside a write").await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_cap_set_beside_a_write_in_flight_waits_for_it_and_counts_it() -> TestResult {
    let (pg, _guard) = fixture().await;
    let (account, member) = (person(&pg).await?, person(&pg).await?);
    let group = group_with_account(&pg, account).await?;
    join(&pg, group, member, Relation::Editor).await?;
    // The store is capped; the member is not, yet.
    cap(&pg, account, 100).await?;

    let unit = reconciled_write(&pg, space(group), member.into_inner()).await?;
    // The host caps the member at one and adds a memory in their own space,
    // in one transaction.
    let host = tokio::spawn({
        let pg = pg.clone();
        async move {
            let mut tx = platform_tx(&pg).await?;
            sqlx::query("SELECT proxiima_core.set_holder_cap($1, 1, NULL)")
                .bind(member.into_inner())
                .execute(&mut *tx)
                .await
                .map_err(map_err)?;
            insert_version(&mut tx, member, member.into_inner(), None, None)
                .await
                .map_err(map_err)?;
            commit_with_holder_caps(tx).await
        }
    });
    wait_for_lock_waiters(&pg, 1).await?;
    commit_with_holder_caps(unit).await?;
    assert_eq!(
        refused_rule(host.await?),
        StorageRule::HolderCapMemories,
        "the cap waited for the write and counts it"
    );
    assert_eq!(held(&pg, member).await?, 1);
    assert_counters_equal_recount(&pg, &[account, member], "a cap beside a write").await?;
    Ok(())
}

#[tokio::test]
async fn a_forget_commits_while_an_erase_that_holds_its_space_waits_for_the_series() -> TestResult {
    let (pg, _guard) = fixture().await;
    let owner = person(&pg).await?;
    cap(&pg, owner, 100).await?;
    let series = write(&pg, owner, owner).await?;
    write(&pg, owner, owner).await?;
    let lock_series = "SELECT pg_advisory_xact_lock(
                           hashtextextended('proxiima-memory-handle:' || $1::text, 0))";

    // The forget holds the owner's fence shared and the series, as the forget
    // verb does, and has not committed.
    let mut forget = pg.pool_for_tests().begin().await?;
    lock_owner_fence_shared_tx(&mut forget, &owner).await?;
    sqlx::query(lock_series)
        .bind(series)
        .execute(&mut *forget)
        .await?;
    sqlx::query("UPDATE proxiima_core.memory SET forgotten_at = now() WHERE t = $1")
        .bind(series)
        .execute(&mut *forget)
        .await?;

    // A source erase takes the fence shared and its hold on the space, then
    // waits for the series, as `open_erase_bookkeeping` orders them.
    let mut erase = pg.pool_for_tests().begin().await?;
    lock_owner_fence_shared_tx(&mut erase, &owner).await?;
    sqlx::query("SELECT proxiima_core.holder_hold($1)")
        .bind(owner.into_inner())
        .execute(&mut *erase)
        .await?;
    let waiting = tokio::spawn(async move {
        sqlx::query(lock_series)
            .bind(series)
            .execute(&mut *erase)
            .await?;
        Ok::<_, sqlx::Error>(erase)
    });
    wait_for_lock_waiters(&pg, 1).await?;

    // The forget's commit needs nothing the erase holds.
    commit_with_holder_caps(forget).await?;
    waiting.await??.rollback().await?;
    assert_eq!(held(&pg, owner).await?, 1);
    assert_counters_equal_recount(&pg, &[owner], "a forget beside an erase").await?;
    Ok(())
}

#[tokio::test]
async fn an_account_named_after_a_reconciled_write_is_the_holder_checked() -> TestResult {
    let (pg, _guard) = fixture().await;
    let (old, new) = (person(&pg).await?, person(&pg).await?);
    let group = group_with_account(&pg, old).await?;
    join(&pg, group, new, Relation::Admin).await?;
    cap(&pg, old, 10).await?;
    cap(&pg, new, 0).await?;

    let mut tx = platform_tx(&pg).await?;
    sqlx::query("SET CONSTRAINTS ALL IMMEDIATE")
        .execute(&mut *tx)
        .await?;
    insert_version(&mut tx, space(group), Uuid::now_v7(), None, None).await?;
    set_group_account(&mut tx, group, Some(new)).await?;
    assert_eq!(
        refused_rule(commit_with_holder_caps(tx).await),
        StorageRule::HolderCapMemories
    );
    Ok(())
}

#[tokio::test]
async fn a_unit_that_lifts_the_last_cap_and_sets_one_again_counts_from_the_new_census() -> TestResult
{
    let (pg, _guard) = fixture().await;
    let owner = person(&pg).await?;
    cap(&pg, owner, 1).await?;
    let gone = write(&pg, owner, owner).await?;

    let mut tx = platform_tx(&pg).await?;
    sqlx::query("SET CONSTRAINTS ALL IMMEDIATE")
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE proxiima_core.memory SET forgotten_at = now() WHERE t = $1")
        .bind(gone)
        .execute(&mut *tx)
        .await?;
    for (memories, bytes) in [(None::<i64>, None::<i64>), (Some(0), None)] {
        sqlx::query("SELECT proxiima_core.set_holder_cap($1, $2, $3)")
            .bind(owner.into_inner())
            .bind(memories)
            .bind(bytes)
            .execute(&mut *tx)
            .await?;
    }
    insert_version(&mut tx, owner, owner.into_inner(), None, None).await?;
    assert_eq!(
        refused_rule(commit_with_holder_caps(tx).await),
        StorageRule::HolderCapMemories,
        "the forget before the lift does not offset the addition after it"
    );
    Ok(())
}

#[tokio::test]
async fn an_id_with_a_role_that_is_no_registered_person_counts_against_the_account() -> TestResult {
    let (pg, _guard) = fixture().await;
    let account = person(&pg).await?;
    let group = group_with_account(&pg, account).await?;
    let unregistered = OwnerId::from(UserId::new(Uuid::now_v7()));
    let mut tx = platform_tx(&pg).await?;
    add_group_member(&mut tx, group, unregistered, Relation::Editor).await?;
    tx.commit().await?;
    cap(&pg, account, 100).await?;

    write(&pg, space(group), unregistered).await?;
    assert_eq!(
        holder(&pg, space(group), unregistered.into_inner()).await?,
        Some(account)
    );
    assert_eq!(held(&pg, account).await?, 1);
    assert_counters_equal_recount(&pg, &[account], "a write by an unregistered member").await?;
    Ok(())
}

#[tokio::test]
async fn a_revision_and_a_write_by_the_reviser_in_one_space_both_commit() -> TestResult {
    let (pg, _guard) = fixture().await;
    let (account, author, reviser, other) = (
        person(&pg).await?,
        person(&pg).await?,
        person(&pg).await?,
        person(&pg).await?,
    );
    let group = group_with_account(&pg, account).await?;
    for member in [author, reviser, other] {
        join(&pg, group, member, Relation::Editor).await?;
    }
    let series = write(&pg, space(group), author).await?;
    cap(&pg, account, 100).await?;

    // A third writer holds the space's total.
    let holding = reconciled_write(&pg, space(group), other.into_inner()).await?;
    let open = |pg: PgStorage, revises: Option<Uuid>| async move {
        let mut tx = pg.pool_for_tests().begin().await.map_err(map_err)?;
        sqlx::query("SET CONSTRAINTS ALL IMMEDIATE")
            .execute(&mut *tx)
            .await
            .map_err(map_err)?;
        insert_version(&mut tx, space(group), reviser.into_inner(), revises, None)
            .await
            .map_err(map_err)?;
        commit_with_holder_caps(tx).await
    };
    // The revision moves the series from the author's pair to the reviser's;
    // then the reviser writes a series of their own. Both wait for the total.
    let revision = tokio::spawn(open(pg.clone(), Some(series)));
    wait_for_lock_waiters(&pg, 1).await?;
    let own = tokio::spawn(open(pg.clone(), None));
    wait_for_lock_waiters(&pg, 2).await?;
    commit_with_holder_caps(holding).await?;
    revision.await??;
    own.await??;
    assert_counters_equal_recount(
        &pg,
        &[account, author, reviser, other],
        "a revision beside a write",
    )
    .await?;
    Ok(())
}

/// Emptying a group holds every holder its removals move counts between before
/// the first row leaves (`Proxiima.HolderCaps.batchLockOrder`). Team holds
/// First, with Pia, and Quinn, whose id sorts before Pia's; each is the account
/// of a group of their own. A writer naming Quinn's group's account holds Quinn
/// as a holder: while the emptying waits for Quinn, it holds nothing of Pia's,
/// so a writer naming Pia's group's account commits beside it. Ending First's
/// edge and then Quinn's row one after the other would hold Pia while waiting
/// for Quinn. Once the first writer ends, the emptying takes everyone out and
/// clears the account.
#[tokio::test]
async fn an_emptied_group_holds_every_holder_before_its_first_row_leaves() -> TestResult {
    let (pg, _guard) = fixture().await;
    let (one, other) = (person(&pg).await?, person(&pg).await?);
    let (quinn, pia) = if one.into_inner() < other.into_inner() {
        (one, other)
    } else {
        (other, one)
    };
    let lead = person(&pg).await?;
    let team = group_with_account(&pg, lead).await?;
    let first = group_without_account(&pg, lead).await?;
    join(&pg, first, pia, Relation::Editor).await?;
    join(&pg, team, first.into(), Relation::Editor).await?;
    join(&pg, team, quinn, Relation::Editor).await?;
    let quinns = group_without_account(&pg, quinn).await?;
    let pias = group_without_account(&pg, pia).await?;

    let mut naming = platform_tx(&pg).await?;
    set_group_account(&mut naming, quinns, Some(quinn)).await?;
    let emptying = tokio::spawn({
        let pg = pg.clone();
        async move {
            let mut tx = platform_tx(&pg).await?;
            empty_group(&mut tx, team).await?;
            tx.commit().await.map_err(map_err)
        }
    });
    wait_for_lock_waiters(&pg, 1).await?;
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        name_account(&pg, pias, pia),
    )
    .await
    .expect("the emptying held Pia while it waited for Quinn")?;
    naming.commit().await?;
    emptying.await??;

    let mut tx = platform_tx(&pg).await?;
    let rows: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM proxiima_core.group_memberships WHERE group_id = $1),
                (SELECT count(*) FROM proxiima_core.group_edges WHERE parent_group_id = $1),
                (SELECT count(*) FROM proxiima_core.group_account WHERE group_id = $1)",
    )
    .bind(team.into_inner())
    .fetch_one(&mut *tx)
    .await?;
    tx.rollback().await?;
    assert_eq!(rows, (0, 0, 0), "no member, subgroup or account is left");
    Ok(())
}

/// Emptying a group holds the accounts its removals move counts to before the
/// first row leaves, as it holds the people: Pia, in First under Team, has a
/// role in a group whose account is Xena, and Quinn, directly in Team, in one
/// whose account is Yuri, whose id sorts before Xena's. A writer naming Yuri's
/// own group's account holds Yuri as a holder: while the emptying waits for
/// Yuri, it holds nothing of Xena's, so naming Xena's own group's account
/// commits beside it.
#[tokio::test]
async fn an_emptied_group_holds_the_accounts_of_its_peoples_groups_before_its_first_row_leaves()
-> TestResult {
    let (pg, _guard) = fixture().await;
    let (one, other) = (person(&pg).await?, person(&pg).await?);
    let (yuri, xena) = if one.into_inner() < other.into_inner() {
        (one, other)
    } else {
        (other, one)
    };
    let (pia, quinn, lead) = (person(&pg).await?, person(&pg).await?, person(&pg).await?);
    let team = group_with_account(&pg, lead).await?;
    let first = group_without_account(&pg, lead).await?;
    join(&pg, first, pia, Relation::Editor).await?;
    join(&pg, team, first.into(), Relation::Editor).await?;
    join(&pg, team, quinn, Relation::Editor).await?;
    join(
        &pg,
        group_with_account(&pg, xena).await?,
        pia,
        Relation::Editor,
    )
    .await?;
    join(
        &pg,
        group_with_account(&pg, yuri).await?,
        quinn,
        Relation::Editor,
    )
    .await?;
    let (yuris, xenas) = (
        group_without_account(&pg, yuri).await?,
        group_without_account(&pg, xena).await?,
    );

    let mut naming = platform_tx(&pg).await?;
    set_group_account(&mut naming, yuris, Some(yuri)).await?;
    let emptying = tokio::spawn({
        let pg = pg.clone();
        async move {
            let mut tx = platform_tx(&pg).await?;
            empty_group(&mut tx, team).await?;
            tx.commit().await.map_err(map_err)
        }
    });
    wait_for_lock_waiters(&pg, 1).await?;
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        name_account(&pg, xenas, xena),
    )
    .await
    .expect("the emptying held Xena while it waited for Yuri")?;
    naming.commit().await?;
    emptying.await??;
    Ok(())
}

/// Moving a group holds every holder both its edges move counts between before
/// the old edge leaves (`Proxiima.HolderCaps.batchLockOrder`). First, with
/// Pia, sits in Old and moves into Team, whose account is Quinn, whose id
/// sorts before Pia's. A writer naming Quinn's own group's account holds Quinn
/// as a holder: while the move waits for Quinn, it holds nothing of Pia's, so a
/// writer naming Pia's own group's account commits beside it. Removing the old
/// edge and then adding the new one would hold Pia while waiting for Quinn.
/// Once the first writer ends, First sits in Team alone.
#[tokio::test]
async fn a_moved_group_holds_the_accounts_it_enters_before_its_old_edge_leaves() -> TestResult {
    let (pg, _guard) = fixture().await;
    let (one, other) = (person(&pg).await?, person(&pg).await?);
    let (quinn, pia) = if one.into_inner() < other.into_inner() {
        (one, other)
    } else {
        (other, one)
    };
    let lead = person(&pg).await?;
    let old = group_without_account(&pg, lead).await?;
    let first = group_without_account(&pg, lead).await?;
    join(&pg, first, pia, Relation::Editor).await?;
    join(&pg, old, first.into(), Relation::Editor).await?;
    let team = group_with_account(&pg, quinn).await?;
    let quinns = group_without_account(&pg, quinn).await?;
    let pias = group_without_account(&pg, pia).await?;

    let mut naming = platform_tx(&pg).await?;
    set_group_account(&mut naming, quinns, Some(quinn)).await?;
    let moving = tokio::spawn({
        let pg = pg.clone();
        async move {
            let mut tx = platform_tx(&pg).await?;
            move_group(&mut tx, first, team, Relation::Viewer).await?;
            tx.commit().await.map_err(map_err)
        }
    });
    wait_for_lock_waiters(&pg, 1).await?;
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        name_account(&pg, pias, pia),
    )
    .await
    .expect("the move held Pia while it waited for Quinn")?;
    naming.commit().await?;
    moving.await??;

    let mut tx = platform_tx(&pg).await?;
    let parents: Vec<(Uuid, Relation)> = sqlx::query_as(
        "SELECT parent_group_id, relation FROM proxiima_core.group_edges WHERE child_group_id = $1",
    )
    .bind(first.into_inner())
    .fetch_all(&mut *tx)
    .await?;
    tx.rollback().await?;
    assert_eq!(parents, vec![(team.into_inner(), Relation::Viewer)]);
    Ok(())
}

#[tokio::test]
async fn a_persons_erase_is_refused_while_they_are_a_groups_account() -> TestResult {
    let (pg, _guard) = fixture().await;
    let account = person(&pg).await?;
    let user = UserId::new(account.into_inner());
    let group = group_with_account(&pg, account).await?;
    let erase = |pg: PgStorage| async move {
        pg.erase_personal_owner(
            &EraseAuthorization::new_for_tests(OwnerEraseTarget::PersonalOwner {
                user_id: user,
                drop_event_id: "an-account-erased".into(),
            }),
            user,
            &surfaces(),
        )
        .await
    };
    assert_eq!(
        refused_rule(erase(pg.clone()).await),
        StorageRule::GroupAccountAdmin
    );
    let mut tx = platform_tx(&pg).await?;
    set_group_account(&mut tx, group, None).await?;
    tx.commit().await?;
    erase(pg.clone()).await?;
    Ok(())
}
