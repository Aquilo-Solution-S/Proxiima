//! The statement that writes a search row.

use proxiima_core::{DecisionV1, FactPayload as _, MemoryId, SqlText, StorageError};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use crate::verbs::decision_sentences;

/// The generated `INSERT INTO <spiice>.projection … FROM <sidecar>` of one
/// schema. [`Self::run`] is the only way to execute it, so a write, a restore,
/// an import, a schema evolution and a rebuild all make a search row alike.
#[derive(Debug, Clone)]
pub(super) struct ProjectionInsert(SqlText);

impl ProjectionInsert {
    pub(super) const fn new(sql: SqlText) -> Self {
        Self(sql)
    }

    /// Write the search row of each memory from its sidecar row, which is
    /// there already, under the lexical language beside it. A decision's holds
    /// the words of the sentences it lists,
    /// so their rows are held first: whoever takes one away waits for this
    /// transaction and finds the search row, or has committed and left none of
    /// its words to copy.
    pub(super) async fn run(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        rows: &[(MemoryId, Option<&str>)],
        schema_id: &str,
    ) -> Result<(), StorageError> {
        if schema_id == DecisionV1::SCHEMA_ID {
            for (memory_id, _) in rows {
                decision_sentences::hold_listed_by(tx, *memory_id).await?;
            }
        }
        let (memory_ids, languages): (Vec<Uuid>, Vec<Option<&str>>) = rows
            .iter()
            .map(|(memory_id, language)| (memory_id.into_inner(), *language))
            .unzip();
        sqlx::query(self.0.clone())
            .bind(&memory_ids)
            .bind(&languages)
            .bind(schema_id)
            .execute(tx.as_mut())
            .await
            .map_err(crate::error::map_err)?;
        Ok(())
    }
}
