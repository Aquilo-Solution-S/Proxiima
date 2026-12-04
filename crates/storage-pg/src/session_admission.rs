//! A host's admission of each connection a serving pool opens.

use sqlx::PgConnection;

/// Runs once on every connection a serving pool of the store opens, before
/// the pool lends it: the platform pool and the runtime pool
/// ([`crate::PgPoolConfig::connect_lazy_admitted`],
/// [`crate::PgStorage::connect_serving`]), never the migration connection.
/// An error refuses the connection: no statement of the store runs on it.
/// sqlx then dials again, so an acquire that only meets refusals ends with
/// `PoolTimedOut` at its deadline.
///
/// A host holds session state here that the database checks for as long as
/// the connection lives. Example: a shared advisory lock that a successor
/// process's exclusive lock waits for, so no write of this process commits
/// after the successor's first. Such state holds only where each pooled
/// connection is one server session from connect to close: a direct
/// connection or a session-mode pooler, not transaction mode, which lends a
/// different server session to each transaction.
#[async_trait::async_trait]
pub trait PgSessionAdmission: Send + Sync {
    /// Admit `connection`, or refuse it.
    ///
    /// # Errors
    ///
    /// The refusal; the pool closes the connection and dials again.
    async fn admit(&self, connection: &mut PgConnection) -> Result<(), sqlx::Error>;
}
