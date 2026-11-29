//! On PostgreSQL 16 and later, a role created by a non-superuser keeps an
//! ADMIN-only membership for its creator. The read-only role guard accepts
//! that membership only while neither the session's login nor its active role
//! is a member of the creator, through any chain of grants.

use super::assert_read_only_role;
use proxiima_core::{PgIdent, SqlText, StorageError};
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

/// A read-only role made by a non-superuser `creator`, a separate `pool`
/// login and an unattached role `mid`, unique to one test and rolled back
/// with its transaction.
struct CreatorRoles {
    creator: PgIdent,
    pool: PgIdent,
    mid: PgIdent,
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
            mid: ident("rls_mid"),
            reader: ident("rls_reader"),
        };
        let mut setup = SqlText::new("CREATE ROLE ");
        setup
            .push_ident(&roles.creator)
            .push(" LOGIN NOSUPERUSER NOBYPASSRLS CREATEROLE; CREATE ROLE ")
            .push_ident(&roles.pool)
            .push(" LOGIN NOSUPERUSER NOBYPASSRLS; CREATE ROLE ")
            .push_ident(&roles.mid)
            .push(
                " NOLOGIN NOSUPERUSER NOBYPASSRLS; SET LOCAL createrole_self_grant = ''; SET ROLE ",
            )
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

    /// Runs the guard on `reader` with `session` as `session_user` and
    /// `active` as `current_user` until the transaction ends.
    async fn guard_as(
        &self,
        conn: &mut PgConnection,
        session: &PgIdent,
        active: &PgIdent,
    ) -> Result<Result<(), StorageError>, sqlx::Error> {
        let mut switch = SqlText::new("SET LOCAL SESSION AUTHORIZATION ");
        switch
            .push_ident(session)
            .push("; SET LOCAL ROLE ")
            .push_ident(active);
        sqlx::raw_sql(switch).execute(&mut *conn).await?;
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
    SessionIsCreator,
    PoolSetsRoleInheritingCreator,
}

impl Change {
    const ALL: [Self; 8] = [
        Self::None,
        Self::CreatorInherits,
        Self::CreatorSets,
        Self::PoolIsCreator,
        Self::PoolSetsCreator,
        Self::PoolInheritsCreator,
        Self::SessionIsCreator,
        Self::PoolSetsRoleInheritingCreator,
    ];

    /// The grants of the case, each as (role, member, options).
    fn grants(self, roles: &CreatorRoles) -> Vec<(&PgIdent, &PgIdent, &'static str)> {
        match self {
            Self::None | Self::PoolIsCreator => Vec::new(),
            Self::CreatorInherits => vec![(&roles.reader, &roles.creator, " WITH INHERIT TRUE")],
            Self::CreatorSets => vec![(&roles.reader, &roles.creator, " WITH SET TRUE")],
            Self::PoolSetsCreator => {
                vec![(&roles.creator, &roles.pool, " WITH INHERIT FALSE, SET TRUE")]
            }
            Self::PoolInheritsCreator => {
                vec![(&roles.creator, &roles.pool, " WITH INHERIT TRUE, SET FALSE")]
            }
            // The creator logs in and switches to the pool login.
            Self::SessionIsCreator => {
                vec![(&roles.pool, &roles.creator, " WITH INHERIT FALSE, SET TRUE")]
            }
            // The pool can SET to `mid`, which inherits the creator.
            Self::PoolSetsRoleInheritingCreator => vec![
                (&roles.creator, &roles.mid, " WITH INHERIT TRUE, SET FALSE"),
                (&roles.mid, &roles.pool, " WITH INHERIT FALSE, SET TRUE"),
            ],
        }
    }

    /// The case's `session_user` and `current_user`.
    fn logins(self, roles: &CreatorRoles) -> (&PgIdent, &PgIdent) {
        match self {
            Self::PoolIsCreator => (&roles.creator, &roles.creator),
            Self::SessionIsCreator => (&roles.creator, &roles.pool),
            Self::None
            | Self::CreatorInherits
            | Self::CreatorSets
            | Self::PoolSetsCreator
            | Self::PoolInheritsCreator
            | Self::PoolSetsRoleInheritingCreator => (&roles.pool, &roles.pool),
        }
    }

    /// The creator's membership in the reader after the change.
    fn creator_membership(self) -> (bool, bool, bool, bool) {
        match self {
            Self::CreatorInherits => (true, true, true, false),
            Self::CreatorSets => (true, true, false, true),
            Self::None
            | Self::PoolIsCreator
            | Self::PoolSetsCreator
            | Self::PoolInheritsCreator
            | Self::SessionIsCreator
            | Self::PoolSetsRoleInheritingCreator => (true, true, false, false),
        }
    }

    fn accepted(self) -> bool {
        match self {
            Self::None => true,
            Self::CreatorInherits
            | Self::CreatorSets
            | Self::PoolIsCreator
            | Self::PoolSetsCreator
            | Self::PoolInheritsCreator
            | Self::SessionIsCreator
            | Self::PoolSetsRoleInheritingCreator => false,
        }
    }
}

async fn run(conn: &mut PgConnection, change: Change) -> Result<(), sqlx::Error> {
    // Roles are cluster objects; the rollback removes them on every path,
    // a dropped connection included.
    let mut tx = conn.begin().await?;
    let roles = CreatorRoles::create(&mut tx).await?;
    for (role, member, options) in change.grants(&roles) {
        let mut grant = SqlText::new("GRANT ");
        grant
            .push_ident(role)
            .push(" TO ")
            .push_ident(member)
            .push(options);
        sqlx::raw_sql(grant).execute(&mut *tx).await?;
    }
    let members = roles.reader_members(&mut tx).await?;
    let (session, active) = change.logins(&roles);
    let verdict = roles.guard_as(&mut tx, session, active).await?;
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
async fn read_only_role_accepts_only_an_admin_only_creator_membership_no_pool_login_holds() {
    let mut conn = PgConnection::connect(&proxiima_pg_testkit::admin_url())
        .await
        .expect("PG required for tests");
    for change in Change::ALL {
        run(&mut conn, change)
            .await
            .expect("creator membership case");
    }
    conn.close().await.expect("close admin connection");
}
