//! Narrow storage ports consumed by engine components.
//!
//! The port split keeps storage DTOs in [`crate::storage`] while making
//! each engine path depend on only the capability it needs.

mod access;
mod bundle;
mod cited_blob;
mod cited_blob_delivery;
mod cited_blob_read;
mod cited_blob_reconcile;
mod cursors;
pub(crate) mod delegated_authority;
mod embeddings;
mod fact;
mod goal_heads;
mod goals;
mod handles;
mod host_state;
mod host_state_lifecycle;
mod memory;
pub mod other_stores;
mod owner_inverse;
mod proof;
pub mod publication;
#[cfg(any(test, feature = "testkit"))]
mod rejecting;
mod retention;
mod search_continuations;
mod vector_index;
mod write_session;

pub use crate::goal_collaboration::GoalCollaborationPort;
pub use access::{
    EntryReadRoute, GroupMoveCounts, MemoryTransferVeto, OwnerAccessReadPort,
    OwnerMembershipAdminPort, OwnerTransferPort, VisibleEntry,
};
pub(crate) use bundle::{
    EngineStoragePorts, GoalCommandStoragePorts, QueryStoragePorts, ReadVerbStoragePorts,
};
pub use bundle::{StoragePorts, StoragePortsBuildError, StoragePortsBuilder};
pub use cited_blob::{
    CitedBlobHeld, CitedBlobPort, CitedBlobService, CitedBlobStaged, CitedBlobUploadAborted,
    CitedBlobUploadCompleted, CitedBlobUploadHeader, CitedBlobUploadPrepared,
    MAX_HELD_BLOB_DIGESTS, ReuseProposal, VerifiedPayload,
};
pub use cited_blob_delivery::{
    AdmittedCitedBlobDelivery, CitedBlobDeliveryBindingError, CitedBlobDeliveryPermit,
    CitedBlobDeliveryRequest, CitedBlobDeliveryService, CitedBlobDeliveryTarget,
};
pub use cited_blob_read::{
    AdmittedBlobRead, CitedBlobIntegrityMismatch, CitedBlobReadError, CitedBlobReadPort,
    CitedBlobReadService, VerifiedBlobRead, VerifiedBlobStream, VerifiedCitedBlob,
    VerifiedCitedBlobRead,
};
pub use cited_blob_reconcile::{
    CitedBlobMissingObject, CitedBlobOwnerMissingObject, CitedBlobOwnerReconcileOutcome,
    CitedBlobOwnerReconcilePort, CitedBlobOwnerReconcileService, CitedBlobReconcileOutcome,
    CitedBlobReconcilePort, MAX_RECONCILE_SAMPLE, UnnamedObjects,
};
pub use cursors::SourceCursorPort;
pub use delegated_authority::{
    DelegatedAuthorityError, DelegatedAuthorityService, DelegatedCommand, DelegationGrant,
    DelegationGrantStorage, DelegationId, DelegationIssued, DelegationMutationPermit,
    DelegationRevocation, DelegationStorePort,
};
pub use embeddings::{
    AtRevision, CatchUpCursor, EMBEDDING_RECONCILE_DEFAULT_LIMIT, EmbeddingAnnObservability,
    EmbeddingCatchUp, EmbeddingCatchUps, EmbeddingJobBacklog, EmbeddingJobDiagnostic,
    EmbeddingJobPort, EmbeddingJobState, EmbeddingJobStateParseError, EmbeddingJobStatusCounts,
    EmbeddingMaintenancePort, EmbeddingOrphanCounts, EmbeddingOrphanSweepOutcome,
    EmbeddingPurgeBatch, EmbeddingPurgeOutcome, EmbeddingRecallCanary, EmbeddingRecallStratum,
    EmbeddingReconcileOptions, EmbeddingReconcileOutcome, EmbeddingReconcileScope,
    EmbeddingSpaceCounts, EmbeddingSpaceCoverage, EmbeddingSpaceRole, EmbeddingTextPort,
    EmbeddingWrite, EmbeddingWriteOutcome, EmbeddingWritePort, EmbeddingWriteProof,
    MAX_EMBEDDING_DIAGNOSTIC_UNITS, OpenWrites, OwnerPageUntilOutcome, OwnerReconcileOptions,
    ReconcileBackend, ReconcileBackendProbe, ReconcileCursor, ReconcileStop, ReconcileStopSender,
    ReconcileUntilOutcome, RouteFloorsUntilOutcome, TurnAmongLines, TurnsApart, UnsettledBackends,
    check_diagnostic_unit_count,
};
pub use fact::FactIngestPort;
pub use goal_heads::{
    GoalHeadCause, GoalHeadChange, GoalHeadMove, GoalHeadMoveShapeError, GoalHeadVersion,
};
pub use goals::{GoalReadPort, GoalWritePort, RepeatedGoalEdit, StoredGoal};
pub use handles::{
    CitationHandle, EmbeddingJobHandle, EmbeddingMaintenanceHandle, EmbeddingTextHandle,
    EmbeddingWriteHandle, FactIngestHandle, GoalCollaborationHandle, GoalReadHandle,
    GoalWriteHandle, MemoryAuthoringHandle, MemoryInspectHandle, MemoryReadHandle,
    OwnerAccessReadHandle, OwnerDropProofHandle, OwnerEraseAuthorityHandle, OwnerInverseHandle,
    OwnerMembershipAdminHandle, OwnerTransferHandle, SearchContinuationHandle, SourceCursorHandle,
    WriteSessionFactoryHandle,
};
pub use host_state::{
    GoalWorkCommand, HostStateCommand, HostStateOutcome, HostStateParticipantDescriptor,
    HostStateParticipantId, HostStatePayloadOwners, HostStateReply, HostStateReplyKind,
    HostStateRequest, StateSurfaceName,
};
pub use host_state_lifecycle::{
    HostStateEraseReceipt, HostStateEraseRequest, HostStateEraseScope, HostStateEraseSelection,
    HostStateEraseTableCount, HostStateExportReceipt, HostStateExportRequest,
    HostStateFactCopyLocator,
};
pub use memory::{
    CitationPort, InboundPinFilter, InboundPinQuery, MemoryAuthoringPort, MemoryInspectPort,
    MemoryReadPort, OperatorWriteProof, PinTargetKind,
};
pub use owner_inverse::{OwnerDropProofPort, OwnerEraseAuthorityPort, OwnerInversePort};
pub(crate) use proof::Receives;
pub(crate) use proof::role_held_through_membership;
pub use proof::{
    GroupMovePermit, HostStateWriteOrigin, HostStateWritePermit, MembershipEndpointAuthority,
    MembershipMemberAuthority, MembershipWritePermit, OperatorMaintenanceProof, OwnerWritePermit,
    WriteAuthority,
};
pub use publication::{
    AckOutcome, ClaimToken, ClaimedPublication, PublicationOutboxPort, PublisherId,
    PublisherIdError, ReleaseOutcome,
};
pub use retention::RetentionPort;
pub use search_continuations::{SearchContinuationPlan, SearchContinuationPort};
pub use vector_index::{
    CandidateBound, InMemoryVectorIndex, VectorCandidate, VectorCandidateFilter,
    VectorCandidateKind, VectorCandidateMatcher, VectorCandidatePage, VectorEntry, VectorEntryPage,
    VectorIndex, VectorIndexSweepOutcome, VectorKey, VectorMetadataTarget, VectorPut,
    VectorPutBatchError,
};
pub use write_session::{
    SIDECAR_SESSION_READ_MAX_ROWS, SidecarSessionRead, WriteSession, WriteSessionFactory,
};
