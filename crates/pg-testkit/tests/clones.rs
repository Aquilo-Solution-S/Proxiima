//! Cloning a template: every clone is complete and on its own, and a template
//! somebody is connected to is asked for again until they leave.

use std::time::Duration;

use proxiima_pg_testkit::{
    DbGuard, admin_url, create_db_from_template, create_named_db_from_template, database_exists,
    db_url, drop_db, ensure_template, unique_db_name,
};
use sqlx::{Connection, PgConnection};

/// A template no other test knows, so nothing collects it.
async fn seeded_template() -> String {
    let template = unique_db_name("proxiima_clone_source");
    ensure_template(&template, |pool| async move {
        sqlx::raw_sql(
            "CREATE TABLE note (body text NOT NULL);
             INSERT INTO note VALUES ('from the template')",
        )
        .execute(&pool)
        .await?;
        Ok(())
    })
    .await
    .expect("template");
    template
}

async fn notes(database: &str) -> Vec<String> {
    let mut conn = PgConnection::connect(&db_url(database))
        .await
        .expect("connect to the clone");
    let notes = sqlx::query_scalar("SELECT body FROM note ORDER BY body")
        .fetch_all(&mut conn)
        .await
        .expect("read the clone");
    conn.close().await.expect("close");
    notes
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sixteen_clones_made_at_once_are_complete_and_apart() {
    let template = seeded_template().await;
    let cloning: Vec<_> = (0..16)
        .map(|_| {
            let template = template.clone();
            tokio::spawn(async move {
                create_db_from_template("proxiima_clone_at_once", &template).await
            })
        })
        .collect();
    let mut clones = Vec::new();
    for clone in cloning {
        clones.push(DbGuard::adopt(clone.await.expect("task").expect("clone")));
    }

    for clone in &clones {
        let mut conn = PgConnection::connect(&db_url(clone.name()))
            .await
            .expect("connect to the clone");
        sqlx::query("INSERT INTO note VALUES ('a write of ' || current_database())")
            .execute(&mut conn)
            .await
            .expect("write to the clone");
        conn.close().await.expect("close");
    }
    let later = create_db_from_template("proxiima_clone_later", &template)
        .await
        .map(DbGuard::adopt)
        .expect("a later clone");

    for clone in &clones {
        assert_eq!(
            notes(clone.name()).await,
            [
                format!("a write of {}", clone.name()),
                "from the template".to_owned()
            ],
            "a clone holds the seed and its own write alone"
        );
    }
    assert_eq!(
        notes(later.name()).await,
        ["from the template"],
        "no write of a clone reaches the template"
    );
    drop_db(&template).await.expect("drop the template");
}

/// `PostgreSQL` waits up to five seconds for the session by itself before it
/// refuses, so the test can take that long.
#[tokio::test]
async fn a_template_with_a_session_is_refused_and_cloned_once_it_leaves() {
    let template = seeded_template().await;
    let session = PgConnection::connect(&db_url(&template))
        .await
        .expect("a session on the template");
    let name = unique_db_name("proxiima_clone_waits");
    let cloning = tokio::spawn({
        let (name, template) = (name.clone(), template.clone());
        async move { create_named_db_from_template(&name, &template).await }
    });

    let mut observer = PgConnection::connect(&admin_url()).await.expect("admin");
    // The statement started a second time: the server refused the first.
    let asked_again = async {
        let mut first = None;
        loop {
            let asked: Option<(time::OffsetDateTime, String)> = sqlx::query_as(
                "SELECT query_start, query FROM pg_stat_activity
                  WHERE starts_with(query, 'CREATE DATABASE \"' || $1)",
            )
            .bind(&name)
            .fetch_optional(&mut observer)
            .await
            .expect("read activity");
            if let Some((started, statement)) = asked
                && *first.get_or_insert(started) != started
            {
                return statement;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let statement = tokio::time::timeout(Duration::from_secs(30), asked_again)
        .await
        .expect("the server refuses a template in use");
    let while_refused = database_exists(&name).await.expect("exists");
    session.close().await.expect("the session leaves");
    let cloned = cloning.await.expect("task");
    let without_disk: bool = sqlx::query_scalar(
        "SELECT NOT current_setting('fsync')::boolean
                AND current_setting('server_version_num')::integer >= 150000",
    )
    .fetch_one(&mut observer)
    .await
    .expect("read the settings");
    observer.close().await.expect("close the observer");

    cloned.expect("the retry succeeds");
    let clone = DbGuard::adopt(name);
    assert!(!while_refused, "a refused clone leaves no database");
    assert_eq!(
        statement.ends_with(" STRATEGY FILE_COPY"),
        without_disk,
        "the kit copies files where the server says it may: {statement}"
    );
    assert_eq!(notes(clone.name()).await, ["from the template"]);
    drop_db(&template).await.expect("drop the template");
}
