//! On PostgreSQL 16 and later, a role created by a non-superuser keeps an
//! ADMIN-only membership for its creator. The read-only role guard accepts
//! that membership only while the pool's login can neither be, inherit nor
//! assume the creator.

use super::assert_read_only_role;
use proxiima_core::{PgIdent, SqlText, StorageError};
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

/// A read-only role made by a non-superuser `creator`, and a separate `pool`
/// login, unique to one test and rolled back with its transaction.
struct CreatorRoles {
    creator: PgIdent,
    pool: PgIdent,
    reader: PgIdent,
}

impl CreatorRoles {
    async fn create(conn: &mut PgConnection) -> Result<Self, sqlx::Error> {
        let suffix = Uuid::now_v7().simple().to_string();
        let ident = |prefix: &str| {
            PgIdent::name(&format!("{prefix}_{suffix}")).expect("fixture identifier")
        };
        let roles = Self {
            creator: ident("rls_creator"),
            pool: ident("rls_pool"),
            reader: ident("rls_reader"),
        };
        let mut setup = SqlText::new("CREATE ROLE ");
        setup
            .push_ident(&roles.creator)
            .push(" LOGIN NOSUPERUSER NOBYPASSRLS CREATEROLE; CREATE ROLE ")
            .push_ident(&roles.pool)
            .push(" LOGIN NOSUPERUSER NOBYPASSRLS; SET LOCAL createrole_self_grant = ''; SET ROLE ")
            .push_ident(&roles.creator)
            .push("; CREATE ROLE ")
            .push_ident(&roles.reader)
            .push(" NOLOGIN NOSUPERUSER NOBYPASSRLS NOINHERIT; RESET ROLE");
        sqlx::raw_sql(setup).execute(&mut *conn).await?;
        Ok(roles)
    }

    /// Every membership in `reader`, as (member is creator, ADMIN, INHERIT, SET).
    async fn reader_members(
        &self,
        conn: &mut PgConnection,
    ) -> Result<Vec<(bool, bool, bool, bool)>, sqlx::Error> {
        sqlx::query_as(
            "SELECT m.member = $2::regrole, m.admin_option, m.inherit_option, m.set_option
               FROM pg_auth_members m WHERE m.roleid = $1::regrole",
        )
        .bind(self.reader.as_str())
        .bind(self.creator.as_str())
        .fetch_all(&mut *conn)
        .await
    }

    /// Runs the guard on `reader` with `login` as `current_user` until the
    /// transaction ends.
    async fn guard_as(
        &self,
        conn: &mut PgConnection,
        login: &PgIdent,
    ) -> Result<Result<(), StorageError>, sqlx::Error> {
        let mut set_role = SqlText::new("SET LOCAL ROLE ");
        set_role.push_ident(login);
        sqlx::raw_sql(set_role).execute(&mut *conn).await?;
        Ok(assert_read_only_role(conn, &[], false, self.reader.as_str()).await)
    }
}

/// How each case changes the creator's roles before the guard runs.
#[derive(Clone, Copy, Debug)]
enum Change {
    None,
    CreatorInherits,
    CreatorSets,
    PoolIsCreator,
    PoolSetsCreator,
    PoolInheritsCreator,
}

impl Change {
    fn grant(self, roles: &CreatorRoles) -> Option<SqlText> {
        let (role, member, option) = match self {
            Self::None | Self::PoolIsCreator => return None,
            Self::CreatorInherits => (&roles.reader, &roles.creator, " WITH INHERIT TRUE"),
            Self::CreatorSets => (&roles.reader, &roles.creator, " WITH SET TRUE"),
            Self::PoolSetsCreator => (&roles.creator, &roles.pool, " WITH INHERIT FALSE, SET TRUE"),
            Self::PoolInheritsCreator => {
                (&roles.creator, &roles.pool, " WITH INHERIT TRUE, SET FALSE")
            }
        };
        let mut grant = SqlText::new("GRANT ");
        grant
            .push_ident(role)
            .push(" TO ")
            .push_ident(member)
            .push(option);
        Some(grant)
    }

    /// The creator's membership in the reader after the change.
    fn creator_membership(self) -> (bool, bool, bool, bool) {
        match self {
            Self::CreatorInherits => (true, true, true, false),
            Self::CreatorSets => (true, true, false, true),
            Self::None
            | Self::PoolIsCreator
            | Self::PoolSetsCreator
            | Self::PoolInheritsCreator => (true, true, false, false),
        }
    }

    fn accepted(self) -> bool {
        match self {
            Self::None => true,
            Self::CreatorInherits
            | Self::CreatorSets
            | Self::PoolIsCreator
            | Self::PoolSetsCreator
            | Self::PoolInheritsCreator => false,
        }
    }
}

async fn run(conn: &mut PgConnection, change: Change) -> Result<(), sqlx::Error> {
    // Roles are cluster objects; the rollback removes them on every path,
    // a dropped connection included.
    let mut tx = conn.begin().await?;
    let roles = CreatorRoles::create(&mut tx).await?;
    if let Some(grant) = change.grant(&roles) {
        sqlx::raw_sql(grant).execute(&mut *tx).await?;
    }
    let members = roles.reader_members(&mut tx).await?;
    let login = match change {
        Change::PoolIsCreator => &roles.creator,
        _ => &roles.pool,
    };
    let verdict = roles.guard_as(&mut tx, login).await?;
    tx.rollback().await?;
    assert_eq!(members, [change.creator_membership()], "{change:?}");
    if change.accepted() {
        verdict.unwrap_or_else(|error| panic!("{change:?} refused: {error}"));
    } else {
        let error = verdict.expect_err(&format!("{change:?} accepted"));
        assert!(
            matches!(&error, StorageError::Internal(reason)
                if reason.contains("must be an isolated NOLOGIN read-only role")),
            "{change:?}: {error}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn read_only_role_accepts_only_an_unreachable_admin_only_creator_membership() {
    let mut conn = PgConnection::connect(&proxiima_pg_testkit::admin_url())
        .await
        .expect("PG required for tests");
    for change in [
        Change::None,
        Change::CreatorInherits,
        Change::CreatorSets,
        Change::PoolIsCreator,
        Change::PoolSetsCreator,
        Change::PoolInheritsCreator,
    ] {
        run(&mut conn, change)
            .await
            .expect("creator membership case");
    }
    conn.close().await.expect("close admin connection");
}
