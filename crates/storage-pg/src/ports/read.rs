use proxiima_core::read_models::MemorySchemaSpec;
use proxiima_core::storage_ports::CitationPort;
use proxiima_core::verbs::query::FactCitations;
use proxiima_core::{MemoryId, OwnerId, StorageError};

use crate::{PgStorage, verbs};

#[async_trait::async_trait]
impl CitationPort for PgStorage {
    async fn facts_citing_object(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
        read_owners: &[OwnerId],
        cited_object_id: uuid::Uuid,
        schemas: &[MemorySchemaSpec],
        after: Option<proxiima_core::verbs::query::FactCitationCursor>,
        limit: u32,
    ) -> Result<proxiima_core::verbs::query::FactCitationPage, StorageError> {
        let mut read =
            crate::owner_scope::begin_owner_read_snapshot(&self.pool, owner_scope).await?;
        verbs::query::facts_citing_object_on_connection(
            &mut read,
            &self.sidecars,
            read_owners,
            cited_object_id,
            schemas,
            after,
            limit,
        )
        .await
    }

    async fn citations_of_facts(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
        read_owners: &[OwnerId],
        fact_memory_ids: &[MemoryId],
    ) -> Result<FactCitations, StorageError> {
        let mut read = crate::owner_scope::begin_owner_read(&self.pool, owner_scope).await?;
        verbs::query::citations_of_facts_on_connection(&mut read, read_owners, fact_memory_ids)
            .await
    }
}
