//! Engine owner erase methods — abandonment-only.

use super::Engine;
use crate::authz::{AuthProvenance, AuthzContext, SystemHold};
use crate::error::ProtocolError;
use crate::owner_inverse::{
    ArchiveEntry, ArchiveFileError, ArchiveFiles, ArchiveImportError, EraseAuthorization,
    ExportAuthorization, FilePlacements, ImportAuthorization, ImportLease, OwnerEraseContext,
    OwnerEraseOutcome, OwnerEraseRefusal, OwnerEraseTarget, OwnerExportContext, OwnerExportStream,
    OwnerExportTarget, OwnerExportTrailer, OwnerImport, OwnerImportError, OwnerImportOutcome,
    OwnerImportReceipt, OwnerMoves, OwnerSurfaces, PersonContentOutcome, PlacedObjects,
    RemovalError, StagedOwnerImport, StoredPersonContentOutcome, VouchedContentErase,
    VouchedRemoval,
};
use crate::storage_ports::{OperatorMaintenanceProof, OwnerEraseAuthorityHandle};
use crate::{EmbeddingAnnObservability, EmbeddingOrphanSweepOutcome};
use crate::{GroupId, SourceId, UserId};

/// The verdict of [`Engine::admit_erase`].
enum EraseAdmission {
    /// Authorized: the token storage requires before it will delete.
    Admitted(EraseAuthorization),
    /// Turned away with the operation ID carried by the receipt.
    Refused(OwnerEraseOutcome),
}

/// What shows that a personal owner was dropped.
enum DropEvidence<'a> {
    /// A group owner declares no drop event; storage rechecks abandonment.
    None,
    /// The host's drop proof port is asked.
    AskHost {
        user_id: UserId,
        drop_event_id: &'a str,
    },
    /// The host's signed claims vouched for it ([`VouchedRemoval`]).
    Vouched,
}

/// The answer to an authority question, or the port that must give it.
enum Authority<'a> {
    Settled(bool),
    Ask(&'a OwnerEraseAuthorityHandle),
}

impl Engine {
    /// The one place the owner-inverse lanes learn which tables exist.
    ///
    /// Every leg, including `owner_pinned`, comes off the spiice contracts —
    /// via `TransferRule::RetainAtSource` for that one — so the Postgres
    /// adapter's `pg_sidecar!(owner_pinned: true)` flag is a second source
    /// core can see, and it is checked against this one when the sidecar
    /// registry freezes.
    pub(crate) fn owner_surfaces(&self) -> OwnerSurfaces {
        OwnerSurfaces::for_registry(&self.registry)
    }

    fn erase_context(authz: &AuthzContext, target: OwnerEraseTarget) -> OwnerEraseContext {
        OwnerEraseContext::new(
            uuid::Uuid::now_v7(),
            target,
            Some(authz.subject()),
            authz.auth_path(),
            time::OffsetDateTime::now_utc(),
        )
    }

    fn export_context(authz: &AuthzContext, target: OwnerExportTarget) -> OwnerExportContext {
        OwnerExportContext::new(
            uuid::Uuid::now_v7(),
            target,
            Some(authz.subject()),
            authz.auth_path(),
            time::OffsetDateTime::now_utc(),
        )
    }

    /// Shared by erase, export, import and operator maintenance. A System
    /// context grants only with the seal of this engine's witness itself:
    /// core's own unsealed hook context, another engine's seal and a context
    /// sealer's seal grant nothing.
    /// `Proxiima.ErasureExport.inverseAuthority`,
    /// `Proxiima.ErasureExport.only_the_witness_grants_an_owner_inverse`,
    /// `Proxiima.Authentication.the_context_sealer_only_writes`.
    fn authority_for(&self, authz: &AuthzContext) -> Authority<'_> {
        match authz.auth_path() {
            AuthProvenance::Delegated => Authority::Settled(false),
            AuthProvenance::System => {
                Authority::Settled(match authz.system_hold(&self.system_authority_binding) {
                    Some(SystemHold::Witness) => true,
                    Some(SystemHold::ContextSealer) | None => false,
                })
            }
            AuthProvenance::HostBearer => match &self.storage.owner_inverse.erase_authority {
                Some(port) => Authority::Ask(port),
                None => Authority::Settled(false),
            },
        }
    }

    /// Whether the authority port grants this erase.
    ///
    /// # Errors
    ///
    /// Returns `internal` when the port cannot answer because callers treat `Unauthorized` as permanent.
    pub(in crate::engine) async fn erase_authority_grants(
        &self,
        authz: &AuthzContext,
        target: &OwnerEraseTarget,
    ) -> Result<bool, ProtocolError> {
        let port = match self.authority_for(authz) {
            Authority::Settled(verdict) => return Ok(verdict),
            Authority::Ask(port) => port,
        };
        port.may_erase_owner(authz, target)
            .await
            .map_err(|e| ProtocolError::internal(format!("may_erase_owner: {e}")))
    }

    /// Whether the authority port grants this export. Same seam, same rule as
    /// [`Self::erase_authority_grants`]: a failure to ask is not a `no`.
    ///
    /// # Errors
    ///
    /// Returns internal when the authority port cannot answer.
    async fn export_authority_grants(
        &self,
        authz: &AuthzContext,
        target: &OwnerExportTarget,
    ) -> Result<bool, ProtocolError> {
        let port = match self.authority_for(authz) {
            Authority::Settled(verdict) => return Ok(verdict),
            Authority::Ask(port) => port,
        };
        port.may_export_owner(authz, target)
            .await
            .map_err(|e| ProtocolError::internal(format!("may_export_owner: {e}")))
    }

    /// Whether the authority port grants this import. Same seam, same rule as
    /// [`Self::erase_authority_grants`].
    ///
    /// # Errors
    ///
    /// Returns internal when the authority port cannot answer.
    async fn import_authority_grants(
        &self,
        authz: &AuthzContext,
        target: &OwnerExportTarget,
    ) -> Result<bool, ProtocolError> {
        let port = match self.authority_for(authz) {
            Authority::Settled(verdict) => return Ok(verdict),
            Authority::Ask(port) => port,
        };
        port.may_import_owner(authz, target)
            .await
            .map_err(|e| ProtocolError::internal(format!("may_import_owner: {e}")))
    }

    /// Whether the authority port grants operator maintenance. Same seam, same
    /// rule as [`Self::erase_authority_grants`].
    ///
    /// # Errors
    ///
    /// Returns internal when the authority port cannot answer.
    async fn operator_maintenance_authorized(
        &self,
        authz: &AuthzContext,
    ) -> Result<bool, ProtocolError> {
        let port = match self.authority_for(authz) {
            Authority::Settled(verdict) => return Ok(verdict),
            Authority::Ask(port) => port,
        };
        port.may_perform_operator_maintenance(authz)
            .await
            .map_err(|e| ProtocolError::internal(format!("may_perform_operator_maintenance: {e}")))
    }

    /// Owner-agnostic embedding ANN health signals.
    ///
    /// Requires a System context sealed by this engine's
    /// [`crate::SystemAuthority`] or explicit operator-maintenance
    /// authorization; owner-erase approval alone does not admit the read.
    ///
    /// # Errors
    ///
    /// Returns forbidden when the caller lacks operator authority, or internal
    /// when the storage read fails.
    pub async fn embedding_ann_observability(
        &self,
        authz: &AuthzContext,
    ) -> Result<EmbeddingAnnObservability, ProtocolError> {
        if !self.operator_maintenance_authorized(authz).await? {
            return Err(ProtocolError::forbidden(
                "embedding ANN observability requires operator maintenance authorization",
            ));
        }
        self.storage
            .owner_inverse
            .embedding_maintenance
            .embedding_ann_observability(
                self.embedding_runtime_policy(),
                OperatorMaintenanceProof::new(),
            )
            .await
            .map_err(|e| ProtocolError::internal(format!("embedding_ann_observability: {e}")))
    }

    /// Sweep orphaned embedding infrastructure rows.
    ///
    /// This is crash-residue maintenance only. Owner erase remains
    /// synchronous and cannot rely on this sweep for lawful wipe semantics.
    ///
    /// # Errors
    ///
    /// Returns forbidden when the caller lacks operator authority, or internal
    /// when the storage sweep fails.
    pub async fn sweep_orphan_embedding_rows(
        &self,
        authz: &AuthzContext,
    ) -> Result<EmbeddingOrphanSweepOutcome, ProtocolError> {
        if !self.operator_maintenance_authorized(authz).await? {
            return Err(ProtocolError::forbidden(
                "embedding orphan sweep requires operator maintenance authorization",
            ));
        }
        self.storage
            .owner_inverse
            .embedding_maintenance
            .sweep_orphan_embedding_rows(OperatorMaintenanceProof::new())
            .await
            .map_err(|e| ProtocolError::internal(format!("sweep_orphan_embedding_rows: {e}")))
    }

    async fn verify_personal_owner_drop(
        &self,
        user_id: UserId,
        drop_event_id: &str,
    ) -> Result<bool, OwnerEraseRefusal> {
        let Some(port) = &self.storage.owner_inverse.owner_drop_proof else {
            return Err(OwnerEraseRefusal::DropProofPortUnavailable);
        };
        match port
            .verify_personal_owner_dropped(user_id, drop_event_id)
            .await
        {
            Ok(true) => Ok(true),
            // "the port says the owner still exists" and "the port could not
            // be asked" are different facts, and the refusal enum already
            // carries both. Reporting an outage as `PersonalDropNotVerified`
            // hands the operator a receipt reading "the user is still there",
            // so a lawful erase is dropped instead of retried.
            Ok(false) => Err(OwnerEraseRefusal::PersonalDropNotVerified),
            Err(error) => {
                tracing::warn!(%error, "owner drop proof could not be verified");
                Err(OwnerEraseRefusal::DropProofPortUnavailable)
            }
        }
    }

    /// Mint the attempt ID before checking authority or personal-drop proof.
    /// Refusals return it to the host, which owns any durable audit record.
    /// `Proxiima.ErasureExport.eraseReceiptOutcomes`.
    ///
    /// Drain shared-database users to one release before admitting owner erase,
    /// because the fencing protocol can differ between releases.
    ///
    /// A group owner declares no drop event; its abandonment is what storage
    /// rechecks under lock instead.
    async fn admit_erase(
        &self,
        authz: &AuthzContext,
        target: OwnerEraseTarget,
        drop: DropEvidence<'_>,
    ) -> Result<EraseAdmission, ProtocolError> {
        let audit = Self::erase_context(authz, target.clone());
        let operation_id = audit.operation_id();

        if !self.erase_authority_grants(authz, &target).await? {
            return Ok(EraseAdmission::Refused(OwnerEraseOutcome::Unauthorized {
                operation_id,
            }));
        }

        let drop_proof_verified = match drop {
            DropEvidence::None => false,
            DropEvidence::Vouched => true,
            DropEvidence::AskHost {
                user_id,
                drop_event_id,
            } => match self
                .verify_personal_owner_drop(user_id, drop_event_id)
                .await
            {
                Ok(verified) => verified,
                Err(reason) => {
                    return Ok(EraseAdmission::Refused(OwnerEraseOutcome::Refused {
                        operation_id,
                        reason,
                    }));
                }
            },
        };

        Ok(EraseAdmission::Admitted(EraseAuthorization::new(
            audit,
            drop_proof_verified,
        )))
    }

    /// Stream one owner's export as JSON Lines into `sink`.
    ///
    /// Requires owner-erase authority. Export is
    /// non-destructive: personal-owner drop proof does not gate it. The
    /// stream ends with an [`OwnerExportRecord::Trailer`](crate::OwnerExportRecord::Trailer),
    /// which is also returned; a stream without it was cut.
    ///
    /// # Errors
    ///
    /// Returns forbidden when the caller lacks owner-erase authority (no
    /// byte is written), or internal when storage export or a sink write
    /// fails.
    pub async fn export_owner<W: tokio::io::AsyncWrite + Send + Unpin>(
        &self,
        authz: &AuthzContext,
        target: OwnerExportTarget,
        sink: &mut W,
    ) -> Result<OwnerExportTrailer, ProtocolError> {
        if !self.export_authority_grants(authz, &target).await? {
            return Err(ProtocolError::forbidden(
                "owner export requires owner-erase authority",
            ));
        }

        let auth = ExportAuthorization::new(Self::export_context(authz, target));
        let surfaces = self.owner_surfaces();
        self.storage
            .owner_inverse
            .owner_erase
            .export_owner(&auth, &surfaces, sink)
            .await
            .map_err(|e| ProtocolError::internal(format!("export_owner: {e}")))
    }

    /// Read one owner's export stream back into this store, history intact.
    ///
    /// The inverse of [`Self::export_owner`]. The whole stream is read and
    /// checked (`OwnerImport::stage`) before storage runs, and storage
    /// writes it in one transaction that commits only once every row, every
    /// rebuilt surface and the pins the rows project agree with the stream.
    /// Version ids are kept. A pin target the stream does not hold stays an
    /// unavailable endpoint, admitted only when this store holds nothing
    /// under that id. Vectors are left to the embedding reconcile pass.
    ///
    /// An import carries memory, not authority: authority rows are left out
    /// and counted in the receipt ([`OwnerImportReceipt::left`]), and a goal
    /// keeps the request key it was created under, so resending that request
    /// here answers a conflict, not a replay.
    ///
    /// One import takes one owner. Two owners whose memories pin each
    /// other's, such as a person and a team, are not imported into one store
    /// one after the other: whichever arrives second is refused
    /// ([`crate::OwnerImportRefusal::PinTargetHeld`] or
    /// [`crate::OwnerImportRefusal::PinnedAsEndpoint`]), because its rows would turn
    /// the other's endpoints into edges neither stream carried.
    ///
    /// Requires the authority port's import grant for the stream's owner
    /// ([`crate::storage_ports::OwnerEraseAuthorityPort::may_import_owner`]).
    ///
    /// # Errors
    ///
    /// [`OwnerImportError::Refused`] names why the stream or this store
    /// refused it; [`OwnerImportError::Admission`] when the caller lacks the
    /// grant or the source cannot be read; [`OwnerImportError::Storage`]
    /// when storage failed. Nothing is written in any of them.
    pub async fn import_owner<R: tokio::io::AsyncRead + Send + Unpin>(
        &self,
        authz: &AuthzContext,
        source: &mut R,
    ) -> Result<OwnerImportReceipt, OwnerImportError> {
        use tokio::io::AsyncReadExt as _;
        let mut bytes = Vec::new();
        source.read_to_end(&mut bytes).await.map_err(|err| {
            OwnerImportError::Admission(ProtocolError::invalid_argument(
                "source",
                format!("the owner import source could not be read: {err}"),
            ))
        })?;
        let stream = OwnerExportStream::parse(&bytes).map_err(OwnerImportError::Refused)?;
        self.import_owner_stream(authz, stream).await
    }

    /// Import a parsed export stream that names no file, in one transaction.
    ///
    /// # Errors
    ///
    /// Returns the same admission, refusal and storage errors as
    /// [`Self::import_owner`], and
    /// [`crate::OwnerImportRefusal::UnplacedFile`] for a stream that names a
    /// file ([`OwnerExportStream::names_files`]), which
    /// [`Self::import_owner_archive`] imports.
    pub async fn import_owner_stream(
        &self,
        authz: &AuthzContext,
        stream: OwnerExportStream,
    ) -> Result<OwnerImportReceipt, OwnerImportError> {
        let (staged, auth) = self.admit_owner_import(authz, stream).await?;
        self.commit_owner_import(
            staged,
            &auth,
            &FilePlacements::default(),
            PlacedObjects::none(),
        )
        .await
    }

    /// Import an owner archive: its stream, and each file its completed
    /// uploads name from `files`, placed in the object store this engine's
    /// boot assembled ([`Self::with_import_object_store`]) before the one
    /// transaction that writes the receipts naming them. Without such a
    /// store this is [`Self::import_owner_stream`].
    ///
    /// Every file is looked up and its receipt's length held against the
    /// store's bound before any is read, so an archive that lacks one, or
    /// names one this store cannot hold, writes nothing. A file the archive
    /// declares not carried is not placed: its receipts are written at the
    /// place its object would have, and a read answers
    /// [`crate::storage_ports::CitedBlobReadError::NotCarried`] with the
    /// archive's reason. The transaction refuses an object the purge queue
    /// owes or the store no longer holds.
    ///
    /// The object store is the boot's, never the caller's. A caller that
    /// hands in its own store, as the API once took it, does not compile:
    ///
    /// ```compile_fail
    /// # use proxiima_core::owner_inverse::OwnerExportStream;
    /// # use proxiima_core::{ArchiveFiles, AuthzContext, Engine, ImportObjectStore};
    /// # async fn own_store(
    /// #     engine: &Engine,
    /// #     authz: &AuthzContext,
    /// #     stream: OwnerExportStream,
    /// #     files: &mut impl ArchiveFiles,
    /// #     store: &dyn ImportObjectStore,
    /// # ) {
    /// let _ = engine.import_owner_archive(authz, stream, store, files).await;
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// [`ArchiveImportError::FileAbsent`] for a file the archive lacks
    /// without declaring it not carried,
    /// [`ArchiveImportError::ReadFile`] for one it could not read,
    /// [`ArchiveImportError::File`] for one the store refused or did not
    /// take, a store another boot assembled among them, and
    /// [`ArchiveImportError::Import`] with the errors of
    /// [`Self::import_owner`]. An object placed before the refusal, or by
    /// an import whose process stopped, stays under the import's lease until
    /// the lease ends; the drain then removes it unless a receipt names it.
    pub async fn import_owner_archive(
        &self,
        authz: &AuthzContext,
        stream: OwnerExportStream,
        files: &mut impl ArchiveFiles,
    ) -> Result<OwnerImportReceipt, ArchiveImportError> {
        let Some(store) = self.import_objects.as_deref() else {
            return Ok(self.import_owner_stream(authz, stream).await?);
        };
        let (staged, auth) = self.admit_owner_import(authz, stream).await?;
        let max_bytes = store.max_object_bytes();
        let mut placements = FilePlacements::default();
        let mut carried = Vec::new();
        for file in staged.files() {
            let blob_id = file.blob_id();
            match files.entry(blob_id) {
                ArchiveEntry::Carried if file.digests().byte_len > max_bytes => {
                    return Err(ArchiveImportError::File {
                        blob_id,
                        source: ArchiveFileError::TooLarge {
                            byte_len: file.digests().byte_len,
                            max_bytes,
                        },
                    });
                }
                ArchiveEntry::Carried => carried.push(*file),
                ArchiveEntry::NotCarried(reason) => {
                    let locator = store
                        .locate(&self.system_authority_binding, file)
                        .map_err(|source| ArchiveImportError::File { blob_id, source })?;
                    placements.declare_not_carried(file, locator, reason);
                }
                ArchiveEntry::Absent => return Err(ArchiveImportError::FileAbsent { blob_id }),
            }
        }
        let lease = ImportLease::mint();
        for file in &carried {
            let blob_id = file.blob_id();
            let bytes = files
                .read(blob_id, file.digests().byte_len.saturating_add(1))
                .await
                .map_err(|source| ArchiveImportError::ReadFile { blob_id, source })?;
            let locator = store
                .place(&self.system_authority_binding, lease, file, bytes)
                .await
                .map_err(|source| ArchiveImportError::File { blob_id, source })?;
            placements.place(file, locator);
        }
        let objects = PlacedObjects::placed(store, lease, &placements);
        Ok(self
            .commit_owner_import(staged, &auth, &placements, objects)
            .await?)
    }

    /// Check `stream` against this store and admit the caller for its
    /// owner, writing nothing.
    async fn admit_owner_import(
        &self,
        authz: &AuthzContext,
        stream: OwnerExportStream,
    ) -> Result<(StagedOwnerImport, ImportAuthorization), OwnerImportError> {
        let surfaces = self.owner_surfaces();
        let staged = OwnerImport::stage(stream, &surfaces, self.store_number())
            .map_err(OwnerImportError::Refused)?;
        if !self
            .import_authority_grants(authz, staged.target())
            .await
            .map_err(OwnerImportError::Admission)?
        {
            return Err(OwnerImportError::Admission(ProtocolError::forbidden(
                "owner import requires the owner's import authority",
            )));
        }
        let auth = ImportAuthorization::new(staged.target().clone());
        Ok((staged, auth))
    }

    /// Write an admitted import in one transaction, each completed upload at
    /// the place its object was given.
    async fn commit_owner_import(
        &self,
        staged: StagedOwnerImport,
        auth: &ImportAuthorization,
        placements: &FilePlacements,
        objects: PlacedObjects<'_>,
    ) -> Result<OwnerImportReceipt, OwnerImportError> {
        let surfaces = self.owner_surfaces();
        let import = staged
            .place(placements)
            .map_err(OwnerImportError::Refused)?;
        match self
            .storage
            .owner_inverse
            .owner_erase
            .import_owner(auth, &import, &objects, &surfaces)
            .await
            .map_err(OwnerImportError::Storage)?
        {
            OwnerImportOutcome::Imported(receipt) => Ok(receipt),
            OwnerImportOutcome::Refused(refusal) => Err(OwnerImportError::Refused(refusal)),
        }
    }

    /// Erase an abandoned group owner and all its owned rows.
    ///
    /// Requires `OwnerEraseAuthorityPort` approval or a System context sealed
    /// by this engine's [`crate::SystemAuthority`].
    /// Storage rechecks abandonment under lock before deleting.
    ///
    /// # Errors
    ///
    /// Returns a protocol error when the authority provider or storage fails.
    pub async fn erase_group_owner(
        &self,
        authz: &AuthzContext,
        group_id: GroupId,
    ) -> Result<OwnerEraseOutcome, ProtocolError> {
        let auth = match self
            .admit_erase(
                authz,
                OwnerEraseTarget::GroupOwner { group_id },
                DropEvidence::None,
            )
            .await?
        {
            EraseAdmission::Admitted(auth) => auth,
            EraseAdmission::Refused(outcome) => return Ok(outcome),
        };
        let surfaces = self.owner_surfaces();
        self.storage
            .owner_inverse
            .owner_erase
            .erase_group_owner(&auth, group_id, &surfaces)
            .await
            .map_err(|e| erase_storage_error("erase_group_owner", &e))
    }

    /// Erase a dropped personal owner and all its owned rows.
    ///
    /// Requires `OwnerEraseAuthorityPort`/system authorization and trusted host
    /// drop proof before storage can receive a deletion token.
    ///
    /// # Errors
    ///
    /// Returns a protocol error when the authority provider or storage fails.
    pub async fn erase_personal_owner(
        &self,
        authz: &AuthzContext,
        user_id: UserId,
        drop_event_id: String,
    ) -> Result<OwnerEraseOutcome, ProtocolError> {
        let target = OwnerEraseTarget::PersonalOwner {
            user_id,
            drop_event_id: drop_event_id.clone(),
        };
        let drop = DropEvidence::AskHost {
            user_id,
            drop_event_id: &drop_event_id,
        };
        self.erase_dropped_person(authz, target, drop)
            .await
            .map_err(|err| match err {
                RemovalError::Admission(err) => err,
                RemovalError::Storage(e) => erase_storage_error("erase_personal_owner", &e),
            })
    }

    /// Erase a removed person on the host's signed word: [`VouchedRemoval`]
    /// stands in for the drop proof port. The erase marks the person removed
    /// even where the store held nothing of them, so a later write for that
    /// person is refused.
    ///
    /// Requires `OwnerEraseAuthorityPort` approval or a System context sealed
    /// by this engine's [`crate::SystemAuthority`].
    ///
    /// # Errors
    ///
    /// [`RemovalError::Admission`] when the authority provider cannot be
    /// asked, [`RemovalError::Storage`] when storage fails.
    pub async fn erase_removed_person(
        &self,
        authz: &AuthzContext,
        removal: VouchedRemoval,
    ) -> Result<OwnerEraseOutcome, RemovalError> {
        let target = OwnerEraseTarget::PersonalOwner {
            user_id: removal.user_id(),
            drop_event_id: removal.drop_event_id().to_owned(),
        };
        self.erase_dropped_person(authz, target, DropEvidence::Vouched)
            .await
    }

    /// Erase a person's own-space content on the host's signed word and keep
    /// the person: [`VouchedContentErase`] names them. Every memory and goal
    /// whose owner is the person, of every kind and schema, core schemas
    /// included, goes in one transaction with the files they cite, their
    /// embeddings and search entries; stored objects are destroyed after the
    /// commit or left as durable purge debt (`cold_object_purge_pending`).
    /// The person's owner row, memberships, grants, settings and the
    /// memories they wrote into other spaces stay, and the person is not
    /// marked removed, so their next write succeeds. A retry after a lost
    /// reply reuses the original vouch, cutoff and move count both; it
    /// completes with zero counts when the first run completed and nothing
    /// came into the space since. A host runs it for its own retention or
    /// inactivity policy.
    /// `Proxiima.ErasureExport.a_content_erase_keeps_the_person_and_leaves_no_content`.
    ///
    /// Requires `OwnerEraseAuthorityPort` approval or a System context sealed
    /// by this engine's [`crate::SystemAuthority`]. The vouch carries the
    /// caller's cutoff and the count of owner moves it read with
    /// [`Self::owner_moves`] when it decided: when the own space holds
    /// anything written after the cutoff the erase takes nothing and answers
    /// [`OwnerEraseRefusal::WrittenAfterCutoff`], and when any series changed
    /// owner since, which may have moved one into the space with its earlier
    /// ids, it takes nothing and answers
    /// [`OwnerEraseRefusal::SeriesMovedSinceDecision`]. A retry after a lost
    /// reply passes the same vouch, so it erases neither a write nor a moved
    /// series that came into the space since. An unrelated move refuses too;
    /// the caller reads the count again and decides again. An owner import
    /// keeps its bundle's version ids and moves no series, so neither check
    /// sees it: a host that imports into the space retires its outstanding
    /// decisions and decides anew after the import. An upload no erased
    /// memory cites, such as one staged since, stays.
    /// `Proxiima.ErasureExport.a_content_erase_takes_no_series_moved_in_since_its_decision`.
    ///
    /// # Errors
    ///
    /// [`RemovalError::Admission`] when the authority provider cannot be
    /// asked, [`RemovalError::Storage`] when storage fails.
    pub async fn erase_person_content(
        &self,
        authz: &AuthzContext,
        vouched: VouchedContentErase,
    ) -> Result<OwnerEraseOutcome, RemovalError> {
        if let Some(bound_store) = vouched.bound_store()
            && bound_store != self.store_number()
        {
            return Err(RemovalError::Admission(ProtocolError::invalid_argument(
                "decision",
                "content decision token does not match this store",
            )));
        }
        let user_id = vouched.user_id();
        let target = OwnerEraseTarget::PersonalOwnerContent {
            user_id,
            cutoff: vouched.cutoff(),
            owner_moves: vouched.moves().count(),
        };
        let auth = match self
            .admit_erase(authz, target, DropEvidence::Vouched)
            .await
            .map_err(RemovalError::Admission)?
        {
            EraseAdmission::Admitted(auth) => auth,
            EraseAdmission::Refused(outcome) => return Ok(outcome),
        };
        let surfaces = self.owner_surfaces();
        self.storage
            .owner_inverse
            .owner_erase
            .erase_personal_owner_content(&auth, user_id, &surfaces)
            .await
            .map_err(RemovalError::Storage)
    }

    /// The store's count of memory series whose owner a committed transfer or
    /// group move changed, for a content erase's decision
    /// ([`VouchedContentErase::from_verified`]). Read it when deciding, with
    /// the cutoff, not when retrying.
    ///
    /// Requires a System context sealed by this engine's
    /// [`crate::SystemAuthority`] or explicit operator-maintenance
    /// authorization; owner-erase approval alone does not admit the read.
    ///
    /// # Errors
    ///
    /// [`RemovalError::Admission`] when the caller lacks that authority,
    /// [`RemovalError::Storage`] when the read fails.
    pub async fn owner_moves(&self, authz: &AuthzContext) -> Result<OwnerMoves, RemovalError> {
        if !self
            .operator_maintenance_authorized(authz)
            .await
            .map_err(RemovalError::Admission)?
        {
            return Err(RemovalError::Admission(ProtocolError::forbidden(
                "the owner move count requires operator maintenance authorization",
            )));
        }
        self.storage
            .owner_inverse
            .owner_erase
            .owner_moves()
            .await
            .map(OwnerMoves::new)
            .map_err(RemovalError::Storage)
    }

    /// Logical counts of a person's own-space content in this store: every
    /// memory and Goal version owned by `user_id` (of every kind and schema,
    /// forgotten versions included) and the distinct files those memories cite.
    /// Matches the exact set [`Self::erase_person_content`] removes
    /// (`Proxiima.ErasureExport.PersonalErase.erases`), never counting uncited
    /// uploads, memories written into another owner's space, or pending
    /// external purge debt (`cold_purge_pending`). An owner this store has
    /// never held answers zero counts; an id held as a group answers
    /// [`PersonContentOutcome::NotAPerson`].
    ///
    /// Requires a System context sealed by this engine's
    /// [`crate::SystemAuthority`] or explicit operator-maintenance
    /// authorization; owner-erase approval alone does not admit the read.
    ///
    /// # Errors
    ///
    /// [`RemovalError::Admission`] when the caller lacks that authority,
    /// [`RemovalError::Storage`] when the read fails.
    pub async fn person_content_counts(
        &self,
        authz: &AuthzContext,
        user_id: UserId,
    ) -> Result<PersonContentOutcome, RemovalError> {
        if !self
            .operator_maintenance_authorized(authz)
            .await
            .map_err(RemovalError::Admission)?
        {
            return Err(RemovalError::Admission(ProtocolError::forbidden(
                "person content counts require operator maintenance authorization",
            )));
        }
        match self
            .storage
            .owner_inverse
            .owner_erase
            .person_content_counts(user_id)
            .await
            .map_err(RemovalError::Storage)?
        {
            StoredPersonContentOutcome::Counts {
                counts,
                owner_moves,
            } => Ok(PersonContentOutcome::Counts {
                counts,
                owner_moves: OwnerMoves::new(owner_moves),
            }),
            StoredPersonContentOutcome::NotAPerson => Ok(PersonContentOutcome::NotAPerson),
        }
    }

    /// The purge queue's rows that still name `owner`: the objects an erase
    /// owes and the store has not yet deleted.
    ///
    /// Requires a System context sealed by this engine's
    /// [`crate::SystemAuthority`] or explicit operator-maintenance
    /// authorization; owner-erase approval alone does not admit the read.
    ///
    /// # Errors
    ///
    /// [`RemovalError::Admission`] when the caller lacks that authority,
    /// [`RemovalError::Storage`] when the read fails.
    pub async fn cold_objects_pending(
        &self,
        authz: &AuthzContext,
        owner: crate::OwnerId,
    ) -> Result<u64, RemovalError> {
        if !self
            .operator_maintenance_authorized(authz)
            .await
            .map_err(RemovalError::Admission)?
        {
            return Err(RemovalError::Admission(ProtocolError::forbidden(
                "the purge queue requires operator maintenance authorization",
            )));
        }
        self.storage
            .owner_inverse
            .owner_erase
            .cold_objects_pending(owner)
            .await
            .map_err(RemovalError::Storage)
    }

    async fn erase_dropped_person(
        &self,
        authz: &AuthzContext,
        target: OwnerEraseTarget,
        drop: DropEvidence<'_>,
    ) -> Result<OwnerEraseOutcome, RemovalError> {
        let auth = match self
            .admit_erase(authz, target, drop)
            .await
            .map_err(RemovalError::Admission)?
        {
            EraseAdmission::Admitted(auth) => auth,
            EraseAdmission::Refused(outcome) => return Ok(outcome),
        };
        let user_id = auth.audit().owner().as_user();
        let surfaces = self.owner_surfaces();
        self.storage
            .owner_inverse
            .owner_erase
            .erase_personal_owner(&auth, user_id, &surfaces)
            .await
            .map_err(RemovalError::Storage)
    }

    /// Erase one source scope for an abandoned group owner.
    /// Storage rechecks abandonment under lock before deleting.
    ///
    /// # Errors
    ///
    /// Returns a protocol error when the authority provider or storage fails.
    pub async fn erase_group_source_scope(
        &self,
        authz: &AuthzContext,
        group_id: GroupId,
        source_id: SourceId,
    ) -> Result<OwnerEraseOutcome, ProtocolError> {
        let target = OwnerEraseTarget::GroupSourceScope {
            group_id,
            source_id: source_id.clone(),
        };
        let auth = match self.admit_erase(authz, target, DropEvidence::None).await? {
            EraseAdmission::Admitted(auth) => auth,
            EraseAdmission::Refused(outcome) => return Ok(outcome),
        };
        let surfaces = self.owner_surfaces();
        // A source scope is a partial owner: the storage verb enqueues only
        // the object keys its own selection orphans, and reports the debt on
        // `cold_object_purge_pending` like every other scope.
        self.storage
            .owner_inverse
            .owner_erase
            .erase_group_source_scope(&auth, group_id, &source_id, &surfaces)
            .await
            .map_err(|e| ProtocolError::internal(format!("erase_group_source_scope: {e}")))
    }

    /// Erase one source scope for a dropped personal owner.
    ///
    /// # Errors
    ///
    /// Returns a protocol error when the authority provider or storage fails.
    pub async fn erase_personal_source_scope(
        &self,
        authz: &AuthzContext,
        user_id: UserId,
        source_id: SourceId,
        drop_event_id: String,
    ) -> Result<OwnerEraseOutcome, ProtocolError> {
        let target = OwnerEraseTarget::PersonalSourceScope {
            user_id,
            source_id: source_id.clone(),
            drop_event_id: drop_event_id.clone(),
        };
        let drop = DropEvidence::AskHost {
            user_id,
            drop_event_id: &drop_event_id,
        };
        let auth = match self.admit_erase(authz, target, drop).await? {
            EraseAdmission::Admitted(auth) => auth,
            EraseAdmission::Refused(outcome) => return Ok(outcome),
        };
        let surfaces = self.owner_surfaces();
        // See `erase_group_source_scope`: the selection decides the debt.
        self.storage
            .owner_inverse
            .owner_erase
            .erase_personal_source_scope(&auth, user_id, &source_id, &surfaces)
            .await
            .map_err(|e| ProtocolError::internal(format!("erase_personal_source_scope: {e}")))
    }
}

/// What an owner erasure answers for a storage failure: a host goal-head
/// port's refusal by name (`Proxiima.Goals.headRefusalAnswer`), anything else
/// as an internal fault of `verb`.
fn erase_storage_error(verb: &str, err: &crate::StorageError) -> ProtocolError {
    super::errors::goal_head_refusal(err)
        .unwrap_or_else(|| ProtocolError::internal(format!("{verb}: {err}")))
}

#[cfg(test)]
#[path = "owner_inverse_purge_tests.rs"]
mod purge_tests;

#[cfg(test)]
mod erase_error_tests {
    use super::erase_storage_error;
    use crate::error::{ErrorCode, ProtocolError};
    use crate::{StorageError, StorageRule};

    #[test]
    fn an_erase_answers_a_goal_head_refusal_by_name() {
        let reason = "the host keeps this series";
        let refused = erase_storage_error(
            "erase_group_owner",
            &StorageError::Refused {
                rule: StorageRule::GoalHeadRefused,
                detail: reason.into(),
            },
        );
        let expected = ProtocolError::invalid_argument("goal", reason);
        assert_eq!(
            (refused.code, refused.message.as_str()),
            (expected.code, expected.message.as_str())
        );
        let boom = StorageError::Internal("boom".into());
        let fault = erase_storage_error("erase_personal_owner", &boom);
        assert_eq!(fault.code, ErrorCode::Internal);
        assert_eq!(
            fault.message,
            ProtocolError::internal(format!("erase_personal_owner: {boom}")).message
        );
    }
}
