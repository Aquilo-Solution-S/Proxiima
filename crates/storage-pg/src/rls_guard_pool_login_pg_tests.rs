//! The guard judges the identities a pool authenticated. On PostgreSQL 16 and
//! later, a role created by a non-superuser keeps an ADMIN-only membership
//! for its creator; a read-only role accepts it only while no role the
//! session's login or active role can SET to has USAGE on the creator.

use super::{assert_read_only_role, assert_runtime_rls};
use proxiima_core::{PgIdent, SqlText, StorageError};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{Connection, PgConnection};
use std::str::FromStr;
use uuid::Uuid;

/// A read-only role made by a non-superuser `creator`, a separate `pool`
/// login and an unattached role `mid`, unique to one case. Every login has
/// `password`.
struct CreatorRoles {
    creator: PgIdent,
    pool: PgIdent,
    mid: PgIdent,
    reader: PgIdent,
    password: String,
}

/// The admin URL with its database named, so a fixture login that takes these
/// options connects to the admin's database rather than one named after it.
fn admin_options() -> PgConnectOptions {
    let options = PgConnectOptions::from_str(&proxiima_pg_testkit::admin_url()).expect("admin URL");
    if options.get_database().is_some() {
        return options;
    }
    // PostgreSQL's default database is the one named after the user.
    let database = options.get_username().to_owned();
    options.database(&database)
}

fn unique_role(prefix: &str, suffix: &str) -> PgIdent {
    PgIdent::name(&format!("{prefix}_{suffix}")).expect("fixture identifier")
}

impl CreatorRoles {
    async fn create(admin: &mut PgConnection) -> Result<Self, sqlx::Error> {
        let suffix = Uuid::now_v7().simple().to_string();
        let roles = Self {
            creator: unique_role("rls_creator", &suffix),
            pool: unique_role("rls_pool", &suffix),
            mid: unique_role("rls_mid", &suffix),
            reader: unique_role("rls_reader", &suffix),
            password: format!("pw_{suffix}"),
        };
        let mut setup = SqlText::new("CREATE ROLE ");
        setup
            .push_ident(&roles.creator)
            .push(" LOGIN NOSUPERUSER NOBYPASSRLS CREATEROLE PASSWORD ")
            .push_literal(&roles.password)
            .expect("fixture password")
            .push("; CREATE ROLE ")
            .push_ident(&roles.pool)
            .push(" LOGIN NOSUPERUSER NOBYPASSRLS PASSWORD ")
            .push_literal(&roles.password)
            .expect("fixture password")
            .push("; CREATE ROLE ")
            .push_ident(&roles.mid)
            .push(" NOLOGIN NOSUPERUSER NOBYPASSRLS; SET createrole_self_grant = ''; SET ROLE ")
            .push_ident(&roles.creator)
            .push("; CREATE ROLE ")
            .push_ident(&roles.reader)
            .push(" NOLOGIN NOSUPERUSER NOBYPASSRLS NOINHERIT; RESET ROLE; RESET createrole_self_grant");
        sqlx::raw_sql(setup).execute(&mut *admin).await?;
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

    /// Runs the guard on `reader` over a connection authenticated as
    /// `login`, with `active` as its `current_user`.
    async fn guard_as(
        &self,
        login: &PgIdent,
        active: &PgIdent,
    ) -> Result<Result<(), StorageError>, sqlx::Error> {
        let options = admin_options()
            .username(login.as_str())
            .password(&self.password);
        let mut conn = PgConnection::connect_with(&options).await?;
        let mut set_role = SqlText::new("SET ROLE ");
        set_role.push_ident(active);
        sqlx::raw_sql(set_role).execute(&mut conn).await?;
        let verdict = assert_read_only_role(&mut conn, &[], false, self.reader.as_str()).await;
        conn.close().await?;
        Ok(verdict)
    }

    async fn drop(self, admin: &mut PgConnection) -> Result<(), sqlx::Error> {
        let mut statement = SqlText::new("DROP ROLE IF EXISTS ");
        statement
            .push_ident(&self.reader)
            .push(", ")
            .push_ident(&self.mid)
            .push(", ")
            .push_ident(&self.pool)
            .push(", ")
            .push_ident(&self.creator);
        sqlx::raw_sql(statement).execute(admin).await.map(|_| ())
    }
}

/// How each case changes the creator's roles before the guard runs.
#[derive(Clone, Copy, Debug)]
enum Change {
    None,
    PoolHoldsInertMembershipInCreator,
    CreatorInherits,
    CreatorSets,
    PoolIsCreator,
    PoolSetsCreator,
    PoolInheritsCreator,
    SessionIsCreator,
    PoolSetsRoleInheritingCreator,
}

impl Change {
    const ALL: [Self; 9] = [
        Self::None,
        Self::PoolHoldsInertMembershipInCreator,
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
            Self::PoolHoldsInertMembershipInCreator => vec![(
                &roles.creator,
                &roles.pool,
                " WITH ADMIN FALSE, INHERIT FALSE, SET FALSE",
            )],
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

    /// The login the case's connection authenticates as, and its active role.
    fn identities(self, roles: &CreatorRoles) -> (&PgIdent, &PgIdent) {
        match self {
            Self::PoolIsCreator => (&roles.creator, &roles.creator),
            Self::SessionIsCreator => (&roles.creator, &roles.pool),
            Self::None
            | Self::PoolHoldsInertMembershipInCreator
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
            | Self::PoolHoldsInertMembershipInCreator
            | Self::PoolIsCreator
            | Self::PoolSetsCreator
            | Self::PoolInheritsCreator
            | Self::SessionIsCreator
            | Self::PoolSetsRoleInheritingCreator => (true, true, false, false),
        }
    }

    fn accepted(self) -> bool {
        match self {
            Self::None | Self::PoolHoldsInertMembershipInCreator => true,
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

async fn run(admin: &mut PgConnection, change: Change) -> Result<(), sqlx::Error> {
    let roles = CreatorRoles::create(admin).await?;
    let observed = async {
        for (role, member, options) in change.grants(&roles) {
            let mut grant = SqlText::new("GRANT ");
            grant
                .push_ident(role)
                .push(" TO ")
                .push_ident(member)
                .push(options);
            sqlx::raw_sql(grant).execute(&mut *admin).await?;
        }
        let members = roles.reader_members(admin).await?;
        let (login, active) = change.identities(&roles);
        let verdict = roles.guard_as(login, active).await?;
        Ok::<_, sqlx::Error>((members, verdict))
    }
    .await;
    roles.drop(admin).await?;
    let (members, verdict) = observed?;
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
async fn read_only_role_accepts_an_admin_only_creator_membership_only_while_no_pool_identity_can_use_it()
 {
    let mut admin = PgConnection::connect_with(&admin_options())
        .await
        .expect("PG required for tests");
    for change in Change::ALL {
        run(&mut admin, change)
            .await
            .expect("creator membership case");
    }
    admin.close().await.expect("close admin connection");
}

/// A login of its own, with `password`, dropped by [`ServingLogin::drop`].
struct ServingLogin {
    login: PgIdent,
    role: PgIdent,
    password: String,
}

impl ServingLogin {
    /// A non-superuser login that can SET to `role`, a plain NOLOGIN role.
    async fn create(admin: &mut PgConnection) -> Result<Self, sqlx::Error> {
        let suffix = Uuid::now_v7().simple().to_string();
        let serving = Self {
            login: unique_role("rls_serving", &suffix),
            role: unique_role("rls_served", &suffix),
            password: format!("pw_{suffix}"),
        };
        let mut setup = SqlText::new("CREATE ROLE ");
        setup
            .push_ident(&serving.login)
            .push(" LOGIN NOSUPERUSER NOBYPASSRLS PASSWORD ")
            .push_literal(&serving.password)
            .expect("fixture password")
            .push("; CREATE ROLE ")
            .push_ident(&serving.role)
            .push(" NOLOGIN NOSUPERUSER NOBYPASSRLS; GRANT ")
            .push_ident(&serving.role)
            .push(" TO ")
            .push_ident(&serving.login)
            .push(" WITH INHERIT FALSE, SET TRUE");
        sqlx::raw_sql(setup).execute(&mut *admin).await?;
        Ok(serving)
    }

    async fn drop(self, admin: &mut PgConnection) -> Result<(), sqlx::Error> {
        let mut statement = SqlText::new("DROP ROLE ");
        statement
            .push_ident(&self.login)
            .push(", ")
            .push_ident(&self.role);
        sqlx::raw_sql(statement).execute(admin).await.map(|_| ())
    }
}

/// Boots the runtime and the platform guard on a pool over `options` whose
/// connections run `init` first, and returns each refusal's message, or
/// `None` where a boot accepted the pool.
async fn refusals(
    options: PgConnectOptions,
    init: Option<SqlText>,
) -> Result<[Option<String>; 2], sqlx::Error> {
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .after_connect(move |conn, _| {
            let init = init.clone();
            Box::pin(async move {
                if let Some(init) = init {
                    sqlx::raw_sql(init).execute(conn).await?;
                }
                Ok(())
            })
        })
        .connect_with(options)
        .await?;
    let runtime = assert_runtime_rls(&pool, &["public"]).await.err();
    let platform = crate::PgPlatformScope::new(pool.clone(), &["public"])
        .await
        .err();
    pool.close().await;
    Ok([runtime, platform].map(|refusal| refusal.map(|error| error.to_string())))
}

#[tokio::test]
async fn a_pool_runs_its_session_and_its_runtime_role_as_its_own_login() {
    let mut admin = PgConnection::connect_with(&admin_options())
        .await
        .expect("PG required for tests");
    let serving = ServingLogin::create(&mut admin)
        .await
        .expect("serving login");
    let (login, role) = (serving.login.clone(), serving.role.clone());
    let admin_user = admin_options().get_username().to_owned();
    let login_options = admin_options()
        .username(login.as_str())
        .password(&serving.password)
        .options([("role", role.as_str())]);
    let mut switch_session = SqlText::new("SET SESSION AUTHORIZATION ");
    switch_session.push_ident(&login);
    let mut switch_role = SqlText::new("SET ROLE ");
    switch_role.push_ident(&role);
    // A superuser URL whose connections switch their session authorization
    // to the serving login.
    let switched_session = refusals(admin_options(), Some(switch_session)).await;
    // The serving login with another role active.
    let switched_role = refusals(login_options, None).await;
    // A superuser login running as a plain role.
    let superuser_login = refusals(admin_options(), Some(switch_role)).await;
    serving.drop(&mut admin).await.expect("drop serving login");
    admin.close().await.expect("close admin connection");
    let switched_session = switched_session.expect("switched session pool connects");
    let [switched_role, _] = switched_role.expect("switched role pool connects");
    let superuser_login = superuser_login.expect("superuser login pool connects");

    let session = format!(
        "session runs as {}, not as the pool's login {admin_user}",
        login.as_str()
    );
    for reason in switched_session {
        let reason = reason.expect("a switched session is refused");
        assert!(reason.contains(&session), "{reason}");
    }
    let runtime = switched_role.expect("a switched runtime role is refused");
    assert!(
        runtime.contains(&format!(
            "runtime role {} is not the pool's login {}",
            role.as_str(),
            login.as_str()
        )),
        "{runtime}"
    );
    let [runtime, platform] =
        superuser_login.map(|reason| reason.expect("a superuser login is refused"));
    assert!(runtime.contains("is not the pool's login"), "{runtime}");
    assert!(
        platform.contains("must obey FORCE ROW LEVEL SECURITY"),
        "{platform}"
    );
}
