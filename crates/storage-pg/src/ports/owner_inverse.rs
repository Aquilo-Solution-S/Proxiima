use proxiima_core::owner_inverse::{
    EraseAuthorization, ExportAuthorization, OwnerEraseOutcome, OwnerEraseTarget,
    OwnerExportTrailer,
};
use proxiima_core::storage_ports::OwnerInversePort;
use proxiima_core::{GroupId, OwnerId, SourceId, StorageError, UserId};

use crate::{PgStorage, verbs};

/// The refusal when the port is asked to erase something other than what `auth` is sealed for.
fn sealed_target(matched: bool) -> Result<(), StorageError> {
    if matched {
        return Ok(());
    }
    Err(StorageError::ConstraintViolation(
        "erase target differs from sealed authorization".into(),
    ))
}

#[async_trait::async_trait]
impl OwnerInversePort for PgStorage {
    async fn erase_group_owner(
        &self,
        auth: &EraseAuthorization,
        group_id: GroupId,
        tables: &proxiima_core::owner_inverse::OwnerSurfaces,
    ) -> Result<OwnerEraseOutcome, StorageError> {
        sealed_target(
            matches!(auth.audit().target(), OwnerEraseTarget::GroupOwner { group_id: authorized } if *authorized == group_id),
        )?;
        let lifecycle = self.host_lifecycle_for_surfaces(tables)?;
        verbs::owner_erase::erase_with_lifecycle(
            &self.pool,
            &self.platform_scope,
            self.cold.as_ref(),
            &self.vectors,
            auth,
            verbs::owner_erase::ErasePlan::owner(OwnerId::from(group_id)),
            tables,
            lifecycle,
            self.goal_heads(),
        )
        .await
    }

    async fn erase_personal_owner(
        &self,
        auth: &EraseAuthorization,
        user_id: UserId,
        tables: &proxiima_core::owner_inverse::OwnerSurfaces,
    ) -> Result<OwnerEraseOutcome, StorageError> {
        sealed_target(
            matches!(auth.audit().target(), OwnerEraseTarget::PersonalOwner { user_id: authorized, .. } if *authorized == user_id),
        )?;
        let lifecycle = self.host_lifecycle_for_surfaces(tables)?;
        verbs::owner_erase::erase_with_lifecycle(
            &self.pool,
            &self.platform_scope,
            self.cold.as_ref(),
            &self.vectors,
            auth,
            verbs::owner_erase::ErasePlan::owner(OwnerId::from(user_id)),
            tables,
            lifecycle,
            self.goal_heads(),
        )
        .await
    }

    async fn erase_personal_owner_content(
        &self,
        auth: &EraseAuthorization,
        user_id: UserId,
        tables: &proxiima_core::owner_inverse::OwnerSurfaces,
    ) -> Result<OwnerEraseOutcome, StorageError> {
        sealed_target(
            matches!(auth.audit().target(), OwnerEraseTarget::PersonalOwnerContent { user_id: authorized, .. } if *authorized == user_id),
        )?;
        let lifecycle = self.host_lifecycle_for_surfaces(tables)?;
        verbs::owner_erase::erase_with_lifecycle(
            &self.pool,
            &self.platform_scope,
            self.cold.as_ref(),
            &self.vectors,
            auth,
            verbs::owner_erase::ErasePlan::content(OwnerId::from(user_id)),
            tables,
            lifecycle,
            self.goal_heads(),
        )
        .await
    }

    async fn erase_group_source_scope(
        &self,
        auth: &EraseAuthorization,
        group_id: GroupId,
        source_id: &SourceId,
        tables: &proxiima_core::owner_inverse::OwnerSurfaces,
    ) -> Result<OwnerEraseOutcome, StorageError> {
        sealed_target(
            matches!(auth.audit().target(), OwnerEraseTarget::GroupSourceScope { group_id: authorized, source_id: source } if *authorized == group_id && source == source_id),
        )?;
        let lifecycle = self.host_lifecycle_for_surfaces(tables)?;
        verbs::owner_erase::erase_with_lifecycle(
            &self.pool,
            &self.platform_scope,
            self.cold.as_ref(),
            &self.vectors,
            auth,
            verbs::owner_erase::ErasePlan::source_scope(auth, source_id),
            tables,
            lifecycle,
            self.goal_heads(),
        )
        .await
    }

    async fn erase_personal_source_scope(
        &self,
        auth: &EraseAuthorization,
        user_id: UserId,
        source_id: &SourceId,
        tables: &proxiima_core::owner_inverse::OwnerSurfaces,
    ) -> Result<OwnerEraseOutcome, StorageError> {
        sealed_target(
            matches!(auth.audit().target(), OwnerEraseTarget::PersonalSourceScope { user_id: authorized, source_id: source, .. } if *authorized == user_id && source == source_id),
        )?;
        let lifecycle = self.host_lifecycle_for_surfaces(tables)?;
        verbs::owner_erase::erase_with_lifecycle(
            &self.pool,
            &self.platform_scope,
            self.cold.as_ref(),
            &self.vectors,
            auth,
            verbs::owner_erase::ErasePlan::source_scope(auth, source_id),
            tables,
            lifecycle,
            self.goal_heads(),
        )
        .await
    }

    async fn export_owner(
        &self,
        auth: &ExportAuthorization,
        tables: &proxiima_core::owner_inverse::OwnerSurfaces,
        sink: &mut (dyn tokio::io::AsyncWrite + Send + Unpin),
    ) -> Result<OwnerExportTrailer, StorageError> {
        let lifecycle = self.host_lifecycle_for_surfaces(tables)?;
        verbs::owner_export::export_owner(
            &self.platform_scope,
            self.store_number,
            auth,
            tables,
            lifecycle,
            sink,
        )
        .await
    }

    async fn import_owner(
        &self,
        auth: &proxiima_core::owner_inverse::ImportAuthorization,
        import: &proxiima_core::owner_inverse::OwnerImport,
        objects: &proxiima_core::owner_inverse::PlacedObjects<'_>,
        tables: &proxiima_core::owner_inverse::OwnerSurfaces,
    ) -> Result<proxiima_core::owner_inverse::OwnerImportOutcome, StorageError> {
        verbs::owner_import::import_owner(
            &self.platform_scope,
            &self.sidecars,
            auth,
            import,
            objects,
            tables,
            &self.goal_heads(),
        )
        .await
    }

    async fn cold_objects_pending(&self, owner: OwnerId) -> Result<u64, StorageError> {
        let mut tx = self.platform_scope.begin().await?;
        let pending: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM proxiima_core.cold_purge_pending WHERE owner_id = $1",
        )
        .bind(owner.into_inner())
        .fetch_one(&mut *tx)
        .await
        .map_err(crate::error::map_err)?;
        tx.rollback().await.map_err(crate::error::map_err)?;
        crate::sidecars::int_to_u64(pending, "cold_purge_pending")
    }

    async fn owner_moves(&self) -> Result<u64, StorageError> {
        let mut tx = self.platform_scope.begin().await?;
        let moves = verbs::owner_erase::owner_moves(&mut tx).await?;
        tx.rollback().await.map_err(crate::error::map_err)?;
        Ok(moves)
    }

    async fn person_content_counts(
        &self,
        user_id: UserId,
    ) -> Result<proxiima_core::owner_inverse::StoredPersonContentOutcome, StorageError> {
        let mut tx = self.platform_scope.begin().await?;
        let outcome = verbs::owner_erase::person_content_counts(&mut tx, user_id).await?;
        tx.rollback().await.map_err(crate::error::map_err)?;
        Ok(outcome)
    }

    async fn given_words(
        &self,
        owner: OwnerId,
        turns: &proxiima_core::verbs::own_erase::TurnSelection<'_>,
        after: Option<proxiima_core::SeriesHandle>,
    ) -> Result<proxiima_core::GivenWordsPage, StorageError> {
        let mut tx = self.platform_scope.begin().await?;
        let page = verbs::series_erase::sentences::given_words(
            &mut tx,
            &self.sidecars,
            owner,
            turns,
            after,
        )
        .await?;
        tx.rollback().await.map_err(crate::error::map_err)?;
        Ok(page)
    }

    async fn given_sentences(
        &self,
        owner: OwnerId,
        turns: &proxiima_core::verbs::own_erase::TurnSelection<'_>,
        limit: usize,
    ) -> Result<Vec<uuid::Uuid>, StorageError> {
        let mut tx = self.platform_scope.begin().await?;
        let given = verbs::series_erase::sentences::given_sentences(
            &mut tx,
            &self.sidecars,
            owner,
            turns,
            limit,
        )
        .await?;
        tx.rollback().await.map_err(crate::error::map_err)?;
        Ok(given)
    }

    async fn begin_conversation_erase(
        &self,
        owner: OwnerId,
        conversation_id: &str,
    ) -> Result<proxiima_core::ConversationErasure, StorageError> {
        verbs::erased_conversations::begin_conversation_erase(
            &self.platform_scope,
            self.store_number,
            self.uuid_generator(),
            owner,
            conversation_id,
        )
        .await
    }
}
