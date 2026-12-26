//! Storage is the only writer of the transaction-local owner scope.

use proxiima_core::{MemoryKind, OwnerId, OwnerScope, SqlText, StorageError};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::error::map_err;
use crate::read_transaction::ReadTransaction;

/// Begin a transaction guarded by authenticated owner authority.
///
/// The returned transaction must execute every statement of the operation,
/// including sidecar reads. Pool queries do not inherit its scope. Each retry
/// must call this function again; commit and rollback remove the local settings.
///
/// # Errors
///
/// Refuses expired authority and propagates database errors without issuing
/// application queries outside the scoped transaction.
pub async fn begin_owner_transaction(
    pool: &PgPool,
    scope: &OwnerScope,
) -> Result<Transaction<'static, Postgres>, StorageError> {
    // One round trip: every owner write opens a transaction.
    let mut sql = SqlText::new(crate::platform_scope::BEGIN_READ_COMMITTED);
    sql.push("; ").push_text(&owner_scope_sql(scope)?);
    let transaction = pool.begin_with(sql).await.map_err(map_err)?;
    // After the wait for a connection, which the authority may not outlive.
    refuse_expired(scope)?;
    Ok(transaction)
}

/// Begin a read under `scope`.
///
/// # Errors
///
/// Refuses a missing or an expired scope; otherwise the database's error.
pub(crate) async fn begin_owner_read(
    pool: &PgPool,
    scope: Option<&OwnerScope>,
) -> Result<ReadTransaction, StorageError> {
    begin_owner_read_with(pool, require_owner_scope(scope)?, &SqlText::new("")).await
}

/// [`begin_owner_read`] with `settings`, statements each led by a `;`, that
/// hold for this read.
///
/// # Errors
///
/// As [`begin_owner_read`].
pub(crate) async fn begin_owner_read_with(
    pool: &PgPool,
    scope: &OwnerScope,
    settings: &SqlText,
) -> Result<ReadTransaction, StorageError> {
    let mut bind = owner_scope_sql(scope)?;
    bind.push_text(settings);
    let read = ReadTransaction::begin(pool, &bind).await.map_err(map_err)?;
    // After the wait for a connection, which the authority may not outlive.
    refuse_expired(scope)?;
    Ok(read)
}

/// What `proxiima_core.search_owner_ids()` answers in a transaction bound to
/// `scope`.
pub(crate) fn search_owners(scope: &OwnerScope) -> Vec<Uuid> {
    let mut owners = owner_ids(scope.readable_owners(MemoryKind::Fact));
    owners.extend(owner_ids(scope.writable_owners(MemoryKind::Fact)));
    owners
}

/// [`begin_owner_read`] for statements that must see one state of the store.
///
/// # Errors
///
/// As [`begin_owner_read`].
pub(crate) async fn begin_owner_read_snapshot(
    pool: &PgPool,
    scope: Option<&OwnerScope>,
) -> Result<ReadTransaction, StorageError> {
    let scope = require_owner_scope(scope)?;
    let read = ReadTransaction::begin_snapshot(pool, &owner_scope_sql(scope)?)
        .await
        .map_err(map_err)?;
    refuse_expired(scope)?;
    Ok(read)
}

fn owner_ids(owners: Vec<OwnerId>) -> Vec<Uuid> {
    owners.into_iter().map(OwnerId::into_inner).collect()
}

pub(crate) fn require_owner_scope(scope: Option<&OwnerScope>) -> Result<&OwnerScope, StorageError> {
    scope.ok_or_else(|| {
        StorageError::ConstraintViolation(
            "authenticated OwnerScope is required for owner-scoped storage".into(),
        )
    })
}

pub(crate) async fn finish_transaction<T>(
    transaction: Transaction<'static, Postgres>,
    result: Result<T, StorageError>,
) -> Result<T, StorageError> {
    match result {
        Ok(value) => {
            transaction.commit().await.map_err(map_err)?;
            Ok(value)
        }
        Err(error) => {
            let _ = transaction.rollback().await;
            Err(error)
        }
    }
}

/// The transaction-local owner settings of `scope`, name and text value:
/// the one list [`owner_scope_sql`] writes and [`live_memory_owners_as`]
/// hands to `proxiima_core.live_memory_owners_as`.
// RLS applies separate ceilings for memory reads and writes, alongside Goal and admin permissions.
fn owner_scope_settings(scope: &OwnerScope) -> [(&'static str, String); 12] {
    // The text form PostgreSQL gives `uuid[]::text`, which the RLS policies
    // cast back with `::uuid[]`.
    fn uuid_array(owners: Vec<OwnerId>) -> String {
        let ids: Vec<String> = owner_ids(owners).iter().map(Uuid::to_string).collect();
        format!("{{{}}}", ids.join(","))
    }
    [
        ("app.proxiima_scope", "owner".to_owned()),
        (
            "app.owner",
            uuid_array(scope.readable_owners(MemoryKind::Fact)),
        ),
        (
            "app.read_abstraction",
            uuid_array(scope.readable_owners(MemoryKind::Abstraction)),
        ),
        (
            "app.read_perspective",
            uuid_array(scope.readable_owners(MemoryKind::Perspective)),
        ),
        ("app.read_goal", uuid_array(scope.goal_reading_owners())),
        (
            "app.write_owner",
            uuid_array(scope.writable_owners(MemoryKind::Fact)),
        ),
        (
            "app.write_abstraction",
            uuid_array(scope.writable_owners(MemoryKind::Abstraction)),
        ),
        (
            "app.write_perspective",
            uuid_array(scope.writable_owners(MemoryKind::Perspective)),
        ),
        ("app.work_goal", uuid_array(scope.goal_working_owners())),
        ("app.manage_owner", uuid_array(scope.managed_owners())),
        ("app.subject", scope.subject().into_inner().to_string()),
        (
            "app.goal_subject",
            scope
                .goal_principal()
                .map(|principal| principal.subject().into_inner().to_string())
                .unwrap_or_default(),
        ),
    ]
}

/// The statement that binds `scope`'s settings to its transaction.
// No header, owner text, or caller-supplied role can enter this text in place
// of the witness: every value is a UUID or a word of this file.
fn owner_scope_sql(scope: &OwnerScope) -> Result<SqlText, StorageError> {
    let mut sql = SqlText::new("SELECT set_config(s.name, s.value, true) FROM (VALUES ");
    for (position, (name, value)) in owner_scope_settings(scope).into_iter().enumerate() {
        sql.push(if position == 0 { "('" } else { ", ('" })
            .push(name)
            .push("', ")
            .push_literal(&value)?
            .push(")");
    }
    sql.push(") AS s(name, value)");
    Ok(sql)
}

fn refuse_expired(scope: &OwnerScope) -> Result<(), StorageError> {
    if scope.is_expired() {
        return Err(StorageError::Forbidden(
            "authenticated owner scope has expired".into(),
        ));
    }
    Ok(())
}

/// `(t, owner_id)` of each live memory of `ids` that `reader` may read,
/// under `reader`'s owner RLS, inside `connection`'s transaction. With no
/// `reader`, the transaction's own scope judges.
///
/// For the host read set (#677): a write is narrowed to its space, but the
/// session may have read anything its caller can read. One statement: the
/// function sets the reader scope in a subtransaction it always rolls back,
/// which puts the transaction's own scope back before the statement ends,
/// so no later statement of the transaction can run under the reader scope,
/// even when this future is dropped mid-probe.
///
/// # Errors
///
/// Expired reader authority, or a database error.
pub(crate) async fn live_memory_owners_as(
    connection: &mut PgConnection,
    reader: Option<&OwnerScope>,
    ids: &[Uuid],
) -> Result<Vec<(Uuid, Uuid)>, StorageError> {
    let (names, values): (Vec<&str>, Vec<String>) = match reader {
        Some(reader) => {
            refuse_expired(reader)?;
            owner_scope_settings(reader).into_iter().unzip()
        }
        None => (Vec::new(), Vec::new()),
    };
    sqlx::query_as(
        "SELECT memory_t, memory_owner
           FROM proxiima_core.live_memory_owners_as($1::text[], $2::text[], $3::uuid[])",
    )
    .bind(names)
    .bind(values)
    .bind(ids)
    .fetch_all(connection)
    .await
    .map_err(map_err)
}

/// Name `owner` as the one owner whose Goal this transaction works, in
/// `app.work_goal`, for every later statement of the Goal work unit:
/// `scope` must work `owner`'s Goals ([`OwnerScope::goal_working_owners`]),
/// or it names none. Under platform scope the platform policy already
/// admits every row, so the setting widens nothing; an owner transaction's
/// Goal writes narrow to `owner`.
pub(crate) async fn bind_goal_work_owner(
    connection: &mut PgConnection,
    scope: &OwnerScope,
    owner: OwnerId,
) -> Result<(), StorageError> {
    let worked: Vec<OwnerId> = scope
        .goal_working_owners()
        .into_iter()
        .filter(|worked| *worked == owner)
        .collect();
    // Only the Goal work unit names an owner here for its platform-scoped writes.
    sqlx::query("SELECT set_config('app.work_goal', $1::uuid[]::text, true)")
        .bind(owner_ids(worked))
        .execute(connection)
        .await
        .map_err(map_err)?;
    Ok(())
}

/// `scope`'s subject's current Group memberships, read on `connection`, an
/// owner-scope transaction bound to `scope`. The database holds the
/// subject's owner-kind and membership projection fences, the locks a
/// membership change takes first, until the transaction ends, so no change
/// commits between this read and that end.
///
/// # Errors
///
/// A transaction not bound to `scope`'s subject, not `READ COMMITTED`, or a
/// stored role that does not decode.
pub(crate) async fn subject_authority(
    connection: &mut PgConnection,
    scope: &OwnerScope,
) -> Result<Vec<proxiima_core::MembershipRow>, StorageError> {
    #[derive(sqlx::FromRow)]
    struct AuthorityRow {
        group_id: Uuid,
        #[sqlx(flatten)]
        role: crate::access::role_columns::RoleColumns,
    }
    sqlx::query_as::<_, AuthorityRow>(
        "SELECT group_id, read_ceiling, write_ceiling, goal_access, administers, manage
           FROM proxiima_core.read_subject_authority($1)",
    )
    .bind(scope.subject().into_inner())
    .fetch_all(connection)
    .await
    .map_err(map_err)?
    .into_iter()
    .map(|row| {
        Ok(proxiima_core::MembershipRow {
            group: proxiima_core::GroupId::new(row.group_id),
            role: row.role.role()?,
        })
    })
    .collect()
}

// Bind the sealed subject's Memory ceilings and Goal access for this transaction only.
pub(crate) async fn bind_owner_scope(
    connection: &mut PgConnection,
    scope: &OwnerScope,
) -> Result<(), StorageError> {
    refuse_expired(scope)?;
    sqlx::raw_sql(owner_scope_sql(scope)?)
        .execute(connection)
        .await
        .map_err(map_err)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use proxiima_core::storage_ports::OwnerWritePermit;
    use proxiima_core::test_fixtures::owner_scope_for_tests;
    use proxiima_core::{MemoryKind, OwnerId, UserId};
    use uuid::Uuid;

    use super::{begin_owner_transaction, live_memory_owners_as};
    use crate::test_fixtures::create_core_db;
    use crate::verbs::forget::forget_pg_tests::{draft, ingest_stamped};

    /// Authority that runs out while its transaction waits for a connection
    /// opens none.
    #[tokio::test]
    async fn a_scope_that_expires_in_the_pools_queue_begins_no_transaction() {
        let (_pg, database) = crate::test_fixtures::fresh_pg("proxiima_expired_scope").await;
        let (url, _) = proxiima_pg_testkit::split_role_urls(&database)
            .await
            .expect("split roles");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("one-connection pool");
        let held = pool.acquire().await.expect("the pool's connection");
        let lifetime = std::time::Duration::from_millis(500);
        let context = proxiima_core::test_fixtures::authenticated_context(
            proxiima_core::AuthzContext::for_subject(
                UserId::new(Uuid::now_v7()),
                proxiima_core::AuthPath::HostBearer,
            )
            .with_expires_at(Some(std::time::SystemTime::now() + lifetime)),
        );
        let scope = context.owner_scope().expect("sealed scope");
        let (transaction, read, snapshot, ()) = tokio::join!(
            begin_owner_transaction(&pool, scope),
            super::begin_owner_read(&pool, Some(scope)),
            super::begin_owner_read_snapshot(&pool, Some(scope)),
            async {
                tokio::time::sleep(lifetime).await;
                drop(held);
            }
        );
        for begun in [transaction.map(drop), read.map(drop), snapshot.map(drop)] {
            assert!(
                matches!(begun, Err(proxiima_core::StorageError::Forbidden(_))),
                "{begun:?}"
            );
        }
    }

    /// The next borrower of the connection starts outside the read, under
    /// nobody's scope.
    #[tokio::test]
    async fn a_dropped_read_wrote_nothing_and_leaves_no_scope() {
        let (_pg, database) = crate::test_fixtures::fresh_pg("proxiima_dropped_read").await;
        let (url, _) = proxiima_pg_testkit::split_role_urls(&database)
            .await
            .expect("split roles");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("one-connection pool");
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let mut read = super::begin_owner_read(&pool, Some(&owner_scope_for_tests(&[owner])))
            .await
            .expect("read");
        assert!(
            owner_setting(&mut read)
                .await
                .contains(&owner.into_inner().to_string())
        );
        let refused = sqlx::query("SELECT proxiima_core.ensure_owner_row($1)")
            .bind(owner.into_inner())
            .execute(&mut *read)
            .await
            .expect_err("a read writes no row");
        let code = refused
            .as_database_error()
            .and_then(sqlx::error::DatabaseError::code);
        assert_eq!(code.as_deref(), Some("25006"), "{refused}");
        drop(read);
        let mut next = pool.acquire().await.expect("the same connection");
        assert_eq!(owner_setting(&mut next).await, "");
    }

    async fn owner_setting(tx: &mut sqlx::PgConnection) -> String {
        sqlx::query_scalar("SELECT current_setting('app.owner')")
            .fetch_one(tx)
            .await
            .expect("app.owner")
    }

    /// The probe reads under the wider reader scope, and a probe dropped
    /// while it waits inside the database leaves no later statement of the
    /// write's transaction under that scope: the probe's own statement
    /// restores the settings, not a second statement the dropped future
    /// would never send (#677).
    #[tokio::test]
    async fn a_dropped_probe_leaves_the_write_scope_in_place() {
        let database = format!("proxiima_test_{}", Uuid::now_v7().simple());
        create_core_db(&database)
            .await
            .expect("PG required for test");
        let (runtime_url, _) = proxiima_pg_testkit::split_role_urls(&database)
            .await
            .expect("split roles");
        let admin = sqlx::PgPool::connect(&proxiima_pg_testkit::db_url(&database))
            .await
            .expect("admin pool");
        // The runtime role: owner RLS applies to it.
        let pool = &sqlx::PgPool::connect(&runtime_url)
            .await
            .expect("runtime pool");
        let writer = OwnerId::from(UserId::new(Uuid::now_v7()));
        let other = OwnerId::from(UserId::new(Uuid::now_v7()));
        let theirs = ingest_stamped(
            &admin,
            &OwnerWritePermit::new_for_tests(other, MemoryKind::Fact),
            &draft(None),
            &[],
            &[],
        )
        .await
        .expect("a Fact of the other owner")
        .memory_id
        .into_inner();
        let reader = owner_scope_for_tests(&[writer, other]);
        let mut tx = begin_owner_transaction(pool, &owner_scope_for_tests(&[writer]))
            .await
            .expect("write transaction");
        let narrow = owner_setting(&mut tx).await;

        // Control: the write scope cannot see the other owner's Fact, the
        // reader scope can, and the write scope is back afterwards.
        assert!(
            live_memory_owners_as(&mut tx, None, &[theirs])
                .await
                .expect("probe")
                .is_empty()
        );
        assert_eq!(
            live_memory_owners_as(&mut tx, Some(&reader), &[theirs])
                .await
                .expect("probe"),
            [(theirs, other.into_inner())]
        );
        assert_eq!(owner_setting(&mut tx).await, narrow);

        // Hold the memory table so the probe blocks inside the function,
        // after it bound the reader scope, then drop it there.
        let mut holder = admin.begin().await.expect("holder");
        sqlx::query("LOCK TABLE proxiima_core.memory IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *holder)
            .await
            .expect("lock");
        let dropped = tokio::time::timeout(
            Duration::from_millis(300),
            live_memory_owners_as(&mut tx, Some(&reader), &[theirs]),
        )
        .await;
        assert!(dropped.is_err(), "the probe waited and was dropped");
        holder.rollback().await.expect("release");

        assert_eq!(
            owner_setting(&mut tx).await,
            narrow,
            "the next statement runs under the write scope"
        );
        assert!(
            live_memory_owners_as(&mut tx, None, &[theirs])
                .await
                .expect("probe")
                .is_empty(),
            "and RLS still hides the other owner's Fact"
        );
        tx.rollback().await.expect("rollback");
        pool.close().await;
        admin.close().await;
        let _ = proxiima_pg_testkit::drop_db(&database).await;
    }
}
