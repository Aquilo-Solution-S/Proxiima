use crate::access::AccessError;
use crate::owner_inverse::{OwnerEraseTarget, OwnerExportTarget};
use crate::storage::StorageError;
use crate::{GroupId, SourceId, UserId};

/// The inverses of storing, at owner scope: destroy an owner's rows, or
/// serialize them.
///
/// Core performs these; it does not decide when they are owed. There is no
/// retention window here, no legal hold, and no journal of who asked. A
/// hosting application that promises
/// its users a right to erasure or a right to a copy calls these verbs at
/// the moment its own rules say to, and records the receipt they hand back
/// if its own rules say to. Core's contribution is that the inverse is
/// COMPLETE and derivable from the declarations, which is the only part a
/// host cannot write for itself.
#[async_trait::async_trait]
pub trait OwnerInversePort: Send + Sync {
    /// Erase every row an abandoned group owner owns.
    ///
    /// External object debt is reported through
    /// `OwnerEraseOutcome::Completed::cold_object_purge_pending` alone: the
    /// erase transaction enqueues every object key it owes in
    /// `cold_purge_pending`, so the receipt is derived from the durable queue
    /// rather than from what the engine had wired.
    async fn erase_group_owner(
        &self,
        auth: &crate::owner_inverse::EraseAuthorization,
        group_id: GroupId,
        tables: &crate::owner_inverse::OwnerSurfaces,
    ) -> Result<crate::owner_inverse::OwnerEraseOutcome, StorageError>;

    /// See [`OwnerInversePort::erase_group_owner`].
    async fn erase_personal_owner(
        &self,
        auth: &crate::owner_inverse::EraseAuthorization,
        user_id: UserId,
        tables: &crate::owner_inverse::OwnerSurfaces,
    ) -> Result<crate::owner_inverse::OwnerEraseOutcome, StorageError>;

    /// Erase every memory, goal and cited file in the person's own space
    /// and keep the person, in one transaction. `auth` is sealed for
    /// [`OwnerEraseTarget::PersonalOwnerContent`] of `user_id`.
    /// `Proxiima.ErasureExport.PersonalErase.erases`.
    async fn erase_personal_owner_content(
        &self,
        auth: &crate::owner_inverse::EraseAuthorization,
        user_id: UserId,
        tables: &crate::owner_inverse::OwnerSurfaces,
    ) -> Result<crate::owner_inverse::OwnerEraseOutcome, StorageError>;

    async fn erase_group_source_scope(
        &self,
        auth: &crate::owner_inverse::EraseAuthorization,
        group_id: GroupId,
        source_id: &SourceId,
        tables: &crate::owner_inverse::OwnerSurfaces,
    ) -> Result<crate::owner_inverse::OwnerEraseOutcome, StorageError>;

    async fn erase_personal_source_scope(
        &self,
        auth: &crate::owner_inverse::EraseAuthorization,
        user_id: UserId,
        source_id: &SourceId,
        tables: &crate::owner_inverse::OwnerSurfaces,
    ) -> Result<crate::owner_inverse::OwnerEraseOutcome, StorageError>;

    /// Stream one owner's export as JSON Lines into `sink`, from one
    /// read-only snapshot, and return the trailer it wrote last.
    ///
    /// On error the sink holds a prefix without a trailer.
    async fn export_owner(
        &self,
        auth: &crate::owner_inverse::ExportAuthorization,
        tables: &crate::owner_inverse::OwnerSurfaces,
        sink: &mut (dyn tokio::io::AsyncWrite + Send + Unpin),
    ) -> Result<crate::owner_inverse::OwnerExportTrailer, StorageError>;

    /// Write one checked owner import in one transaction, or refuse it by
    /// name with nothing written. `import` was staged against `tables`, and
    /// its completed receipts name `objects`. The transaction takes each
    /// object's key lock after the owner's fence, and refuses an object the
    /// purge queue owes or `objects` finds gone
    /// (`Proxiima.ObjectMaintenance.purgeOrder`). Before it writes, it holds
    /// `import` against its own clock with
    /// [`crate::owner_inverse::OwnerImport::check_mint_floor`].
    ///
    /// Defaults to failing, so a backend without an import says so.
    async fn import_owner(
        &self,
        _auth: &crate::owner_inverse::ImportAuthorization,
        _import: &crate::owner_inverse::OwnerImport,
        _objects: &crate::owner_inverse::PlacedObjects<'_>,
        _tables: &crate::owner_inverse::OwnerSurfaces,
    ) -> Result<crate::owner_inverse::OwnerImportOutcome, StorageError> {
        Err(StorageError::Internal(
            "storage backend does not implement owner import".into(),
        ))
    }

    /// The purge queue's rows that still name `owner`.
    async fn cold_objects_pending(&self, owner: crate::OwnerId) -> Result<u64, StorageError>;

    /// The store's count of memory series whose owner a committed transfer
    /// or group move changed, which only grows.
    async fn owner_moves(&self) -> Result<u64, StorageError>;

    /// Logical counts of a person's own-space content (every memory and Goal
    /// version owned by `user_id`, forgotten versions included, and the
    /// distinct files those memories cite) together with the store's owner-move
    /// count from the same snapshot, matching
    /// [`Self::erase_personal_owner_content`]'s selection, or
    /// [`crate::owner_inverse::StoredPersonContentOutcome::NotAPerson`] when
    /// `user_id` is held as a group. An owner the store has never held answers
    /// zero counts.
    ///
    /// Defaults to failing, so a backend without it says so.
    async fn person_content_counts(
        &self,
        _user_id: UserId,
    ) -> Result<crate::owner_inverse::StoredPersonContentOutcome, StorageError> {
        Err(StorageError::Internal(
            "storage backend does not implement person content counts".into(),
        ))
    }

    /// The decisions other spaces hold with sentences of `owner` that go with
    /// `turns` when the person deletes them, by series and after `after`, at
    /// most [`crate::GIVEN_WORDS_PAGE`] of them
    /// (`Proxiima.Decisions.namedBeforehand`).
    ///
    /// Defaults to failing, so a backend without it says so.
    async fn given_words(
        &self,
        _owner: crate::OwnerId,
        _turns: &crate::verbs::own_erase::TurnSelection<'_>,
        _after: Option<crate::SeriesHandle>,
    ) -> Result<crate::GivenWordsPage, StorageError> {
        Err(StorageError::Internal(
            "storage backend does not implement the read of given words".into(),
        ))
    }

    /// The first `limit` sentences [`Self::given_words`] counts, by their ids,
    /// for [`crate::storage_ports::OwnerTransferPort::take_back_sentences`].
    ///
    /// Defaults to failing, so a backend without it says so.
    async fn given_sentences(
        &self,
        _owner: crate::OwnerId,
        _turns: &crate::verbs::own_erase::TurnSelection<'_>,
        _limit: usize,
    ) -> Result<Vec<uuid::Uuid>, StorageError> {
        Err(StorageError::Internal(
            "storage backend does not implement the read of given sentences".into(),
        ))
    }

    /// Mint a memory id strictly above every id the store holds, read the
    /// database's `clock_timestamp()` in the same transaction, and record
    /// `(owner, conversation_id, until_t, said_until)` under `owner`'s
    /// exclusive fence (`Proxiima.Erased.idOfTheYes`,
    /// `Proxiima.Erased.beforeTheYesIsJudgedBy`).
    ///
    /// Defaults to failing, so a backend without it says so.
    async fn begin_conversation_erase(
        &self,
        _owner: crate::OwnerId,
        _conversation_id: &str,
    ) -> Result<crate::ConversationErasure, StorageError> {
        Err(StorageError::Internal(
            "storage backend does not implement conversation erase bounds".into(),
        ))
    }
}

/// THE provider seam for "who may erase an owner".
///
/// Core has no answer and cannot acquire one. Whether a given caller may
/// destroy a given owner's rows is a fact about the hosting application's
/// tenancy, its contracts and its own legal position — a hosted control plane
/// answers it from a role, a single-tenant deployment from an operator
/// group, and a self-hosted install may answer "always". Wiring nothing is a
/// valid deployment and refuses every erase: fail-closed, because the
/// failure mode of guessing wrong is unrecoverable.
///
/// The port is deliberately narrow. It is asked a yes/no question about one
/// target and returns a yes/no answer; it is not consulted for a reason, a
/// deadline, or a policy, because core would then have to interpret one.
/// A System context this engine's [`SystemAuthority`](crate::SystemAuthority)
/// sealed bypasses it — the in-process operator path — and
/// [`AuthProvenance::Delegated`](crate::AuthProvenance::Delegated) can never
/// reach it, since a delegated worker holds a user's authority and erasing an
/// owner is not among a user's powers.
///
/// Export and import share the seam through [`Self::may_export_owner`] and
/// [`Self::may_import_owner`], whose defaults ask the erase question. Export is non-destructive, so a host that wants
/// a looser rule for portability than for erasure overrides it; the default
/// is the conservative one.
#[async_trait::async_trait]
pub trait OwnerEraseAuthorityPort: Send + Sync {
    async fn may_erase_owner(
        &self,
        authz: &crate::AuthzContext,
        target: &OwnerEraseTarget,
    ) -> Result<bool, AccessError>;

    async fn may_export_owner(
        &self,
        authz: &crate::AuthzContext,
        target: &OwnerExportTarget,
    ) -> Result<bool, AccessError> {
        self.may_erase_owner(authz, &target.erase_authority_target())
            .await
    }

    /// Whether `authz` may write `target`'s exported history into this
    /// store. Defaults to the erase question, the conservative answer.
    async fn may_import_owner(
        &self,
        authz: &crate::AuthzContext,
        target: &OwnerExportTarget,
    ) -> Result<bool, AccessError> {
        self.may_erase_owner(authz, &target.erase_authority_target())
            .await
    }

    async fn may_perform_operator_maintenance(
        &self,
        _authz: &crate::AuthzContext,
    ) -> Result<bool, AccessError> {
        Ok(false)
    }
}

/// Trusted host port for personal owner drop verification.
/// Fail-closed: absence or denial means drop is not verified.

#[async_trait::async_trait]
pub trait OwnerDropProofPort: Send + Sync {
    async fn verify_personal_owner_dropped(
        &self,
        user_id: UserId,
        drop_event_id: &str,
    ) -> Result<bool, AccessError>;
}
