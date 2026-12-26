//! Transactions that only read.

use std::ops::{Deref, DerefMut};

use proxiima_core::SqlText;
use sqlx::{PgConnection, PgPool, Postgres, Transaction};

/// A transaction that only reads.
///
/// PostgreSQL refuses a write in it, so it has nothing to commit and ends
/// where it is dropped: the pool takes the connection back and sends the
/// `ROLLBACK` with the check it makes of every returned connection, while
/// the reader goes on.
pub(crate) struct ReadTransaction(Transaction<'static, Postgres>);

impl ReadTransaction {
    /// Begin with the settings `bind` writes, each statement reading what is
    /// committed when it starts.
    pub(crate) async fn begin(pool: &PgPool, bind: &SqlText) -> Result<Self, sqlx::Error> {
        Self::begin_with(
            pool,
            "BEGIN ISOLATION LEVEL READ COMMITTED READ ONLY; ",
            bind,
        )
        .await
    }

    /// [`Self::begin`] for statements that must see one state of the store.
    pub(crate) async fn begin_snapshot(pool: &PgPool, bind: &SqlText) -> Result<Self, sqlx::Error> {
        Self::begin_with(
            pool,
            "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY; ",
            bind,
        )
        .await
    }

    /// One round trip: every read opens a transaction.
    async fn begin_with(
        pool: &PgPool,
        begin: &'static str,
        bind: &SqlText,
    ) -> Result<Self, sqlx::Error> {
        let mut sql = SqlText::new(begin);
        sql.push_text(bind);
        pool.begin_with(sql).await.map(Self)
    }
}

impl Deref for ReadTransaction {
    type Target = PgConnection;

    fn deref(&self) -> &PgConnection {
        &self.0
    }
}

impl DerefMut for ReadTransaction {
    fn deref_mut(&mut self) -> &mut PgConnection {
        &mut self.0
    }
}
