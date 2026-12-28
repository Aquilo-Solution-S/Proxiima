//! Backend-owned write session: one transaction, several Engine writes.

use crate::storage::{AuthorDerivedOutcome, AuthorDerivedRequest, StorageError};
use crate::storage_ports::{
    HostStateParticipantDescriptor, HostStateReply, HostStateRequest, HostStateWritePermit,
    OwnerWritePermit,
};
use crate::verbs::decision::{CorrectionJoin, ShareOutcome};
use crate::verbs::fact_ingest::{AuthorizedFactWrite, FactIngestOutcome};
use crate::verbs::goal_write::{
    CreateGoalAtomicRequest, GoalReplayOutcome, GoalReplayRequest, GoalWriteOutcome,
};
use crate::verbs::own_erase::{SeriesEraseOutcome, SeriesEraseRequest};
use crate::verbs::query::SidecarAtom;
use crate::{MemoryId, SchemaId};

/// Backend ceiling on one [`WriteSession::read_own_sidecar`] answer.
///
/// A precondition check reads the few rows a decision turns on. A read that
/// wants more than this is a query, and queries go through the read ports.
pub const SIDECAR_SESSION_READ_MAX_ROWS: u32 = crate::ledger!(Proxiima.Admission.sidecarReadMax);

/// One spiice-owned read of its OWN registered sidecar surface, run inside
/// the write session's transaction.
///
/// This is the read half of `read → check → append`: a spiice that must see
/// its own rows before deciding what to append needs them read under the
/// same exclusive advisory lock and in the same transaction as the append.
/// A pool-scoped read cannot observe the session's uncommitted changes.
///
/// **Invariant — read-only by construction, not by inspection.** No caller
/// statement crosses this boundary. The backend emits the whole statement
/// from the fields below: one `SELECT` over one registered sidecar table,
/// with equality predicates on that table's own columns and every value
/// bound. There is no position in which a write, a DDL statement, a second
/// statement, or a core-table reference could be expressed, so nothing has
/// to be scanned for keywords. The session hands out no transaction, no
/// connection, and no pool.
///
/// **Invariant — the owner scope is stamped, never asked for.** The backend
/// appends `AND <owner column> = <the permit's owner>` from the resolved
/// [`OwnerWritePermit`], off the table's declared `Surface`. The predicates
/// below can only NARROW that scope; there is no predicate a caller can
/// write that widens it, and none that reaches another owner's rows. A
/// surface declaring no owner column is REFUSED rather than read unscoped.
#[derive(Debug, Clone, Copy)]
pub struct SidecarSessionRead<'a> {
    /// The sidecar table to read. Must be a registered memory-sidecar table
    /// of the frozen registry — that registration IS the declared surface
    /// this read is validated against.
    pub table: &'a str,
    /// `AND`-joined equality predicates over that table's own columns, on
    /// top of the server-stamped owner scope.
    pub predicates: &'a [(&'a str, SidecarAtom)],
    /// Row cap. `None` applies [`SIDECAR_SESSION_READ_MAX_ROWS`], which is
    /// also the ceiling on any value given.
    pub limit: Option<u32>,
}

/// Opens a backend-owned write session (one transaction).
#[async_trait::async_trait]
pub trait WriteSessionFactory: Send + Sync {
    /// Actual host-state registration frozen by the backend at boot.
    ///
    /// Implementations without a participant return `None`. This value is
    /// also the snapshot used by every session created by the factory.
    fn host_state_descriptor(&self) -> Option<HostStateParticipantDescriptor> {
        None
    }

    /// Open the host maintenance lane with a sealed participant/table permit.
    /// Backends without platform storage retain their normal session behavior.
    async fn begin_host_state(
        &self,
        _permit: &HostStateWritePermit,
    ) -> Result<Box<dyn WriteSession>, StorageError> {
        self.begin(None).await
    }

    /// Begin a Goal work unit on `goal` of `permit`'s owner: a permit minted by
    /// the Goal work gate. A scope that writes the owner's Goals keeps its
    /// owner transaction; Goal work by membership alone is fenced the way a
    /// Goal work write is (the membership is resolved again under the owner
    /// fence). A Goal of another owner, or one the caller cannot read, is not
    /// found. Backends without such a fence refuse.
    async fn begin_goal_work(
        &self,
        _permit: &OwnerWritePermit,
        _goal: crate::GoalId,
    ) -> Result<Box<dyn WriteSession>, StorageError> {
        Err(StorageError::ConstraintViolation(
            "this backend does not fence Goal work units".into(),
        ))
    }

    /// Begin a transaction. Drop without [`WriteSession::commit`] rolls back.
    async fn begin(
        &self,
        owner_scope: Option<&crate::OwnerScope>,
    ) -> Result<Box<dyn WriteSession>, StorageError>;

    /// Bounded platform inventory of owners with raw rows of a declared retired
    /// schema, including forgotten admissions and every version. No payloads.
    async fn retired_fact_owners(
        &self,
        _schema: &SchemaId,
        _after: Option<crate::OwnerId>,
    ) -> Result<Vec<crate::OwnerId>, StorageError> {
        Err(StorageError::Unavailable(
            "this backend has no retired Fact inventory".into(),
        ))
    }

    /// Begin the transaction one spiice-scoped erase runs in
    /// ([`WriteSession::erase_series`]).
    ///
    /// A separate begin because the erase's locks come FIRST: the backend
    /// takes the owner's exclusive fence before anything else in the
    /// transaction, where an ordinary session holds it shared from its first
    /// write. Another owner's sessions are not held up.
    /// `permit` is the Admin-level owner permit the engine minted; the
    /// session erases for that owner only.
    ///
    /// # Errors
    ///
    /// `Unavailable` from a backend without a physical erase path, or
    /// storage faults from beginning the transaction.
    async fn begin_series_erase(
        &self,
        permit: &OwnerWritePermit,
    ) -> Result<Box<dyn WriteSession>, StorageError> {
        let _ = permit;
        Err(StorageError::Unavailable(
            "this backend has no spiice-scoped erase".into(),
        ))
    }
}

/// One transaction the Engine can attach several authorized writes to.
#[async_trait::async_trait]
pub trait WriteSession: Send {
    async fn advisory_xact_lock(&mut self, key: i64) -> Result<(), StorageError>;

    /// Serialize this transaction against `key` in SHARED mode
    /// (`pg_advisory_xact_lock_shared`).
    ///
    /// The mode a WRITER of a fenced scope takes. Exclusive is the mode the
    /// scope's ERASER takes, and the point of the pair is that the two are
    /// mutually exclusive while writers are not: many admissions into one
    /// scope proceed together, and the erase of that scope waits for all of
    /// them and is then waited on by all later ones. A writer that took the
    /// exclusive mode instead would be correct and would also serialize
    /// every write into that scope behind every other, which is a
    /// throughput cost with no safety return.
    ///
    /// Shared is NOT sufficient for the read-model precondition below: two
    /// sessions holding the same key shared see each other's absent rows and
    /// both append. Use [`Self::advisory_xact_lock`] for that.
    async fn advisory_xact_lock_shared(&mut self, key: i64) -> Result<(), StorageError>;

    /// Read the spiice's own sidecar rows INSIDE this session's transaction.
    ///
    /// Sees this session's uncommitted writes and is serialized by whatever
    /// [`Self::advisory_xact_lock`] the session already took — which is what
    /// makes a precondition check binding instead of advisory. A lock taken
    /// through [`Self::advisory_xact_lock_shared`] does not make it binding:
    /// it excludes the exclusive holders of that key, not the other shared
    /// ones, so a check-then-append against a concurrent identical writer
    /// needs the exclusive mode.
    ///
    /// Rows come back as JSON objects of the sidecar's own columns; the
    /// spiice deserializes them into its own row type. That is a read
    /// projection of a typed row, not an untyped payload store: the sidecar
    /// remains the typed surface, and nothing is written through this path.
    ///
    /// The rows are the PERMIT'S OWNER'S rows: the backend stamps the owner
    /// scope from `permit` onto the statement, off the table's declared
    /// `Surface`. `read`'s predicates narrow within that scope and cannot
    /// widen it — a caller never names the owner it reads as. See
    /// [`SidecarSessionRead`] for both invariants.
    ///
    /// # Errors
    ///
    /// `ConstraintViolation` when the table is not a registered memory
    /// sidecar, when its surface declares no owner column to scope by, when
    /// a table or column name is not a legal identifier, or when the
    /// predicate list is empty. Storage errors from the read.
    async fn read_own_sidecar(
        &mut self,
        permit: &OwnerWritePermit,
        read: &SidecarSessionRead<'_>,
    ) -> Result<Vec<serde_json::Value>, StorageError>;

    /// Current owned series head whose sidecar columns match, read INSIDE
    /// this session's transaction.
    ///
    /// The transaction-scoped twin of the pool-scoped natural-key lookup
    /// (`MemoryReadPort::owned_series_handle`). "Is there already a live row
    /// for this key" is the other half of a precondition check, and asking
    /// it on the pool answers about a snapshot the append will not be
    /// written against.
    ///
    /// # Errors
    ///
    /// `ConstraintViolation` when the table is not a registered memory
    /// sidecar, when a column name is not a legal identifier, or when no
    /// column is given. Storage errors from the read.
    async fn owned_series_head_memory_id(
        &mut self,
        permit: &OwnerWritePermit,
        schema_id: &SchemaId,
        sidecar_table: &str,
        columns: &[(&str, SidecarAtom)],
    ) -> Result<Option<MemoryId>, StorageError>;

    /// `owner`'s durable minimum embedding route revision, read in this
    /// session's transaction: a unit routing a further write while it holds
    /// its connection reads the minimum there instead of waiting for a
    /// second connection of the pool. The write checks it once more under
    /// the Owner's route revision lock ([`crate::WriteSpaces`]).
    async fn embedding_route_min_revision(
        &mut self,
        owner: &crate::OwnerId,
    ) -> Result<Option<u64>, StorageError>;

    /// The transaction-scoped twin of
    /// [`crate::storage_ports::FactIngestPort::ingest_authorized_fact`].
    async fn ingest_authorized_fact(
        &mut self,
        authorized: &AuthorizedFactWrite,
        embedding_spaces: &crate::WriteSpaces,
    ) -> Result<FactIngestOutcome, StorageError>;

    async fn author_derived(
        &mut self,
        req: &AuthorDerivedRequest<'_>,
        permit: &OwnerWritePermit,
    ) -> Result<AuthorDerivedOutcome, StorageError>;

    async fn forget_memory(
        &mut self,
        permit: &OwnerWritePermit,
        memory_id: MemoryId,
    ) -> Result<(), StorageError>;

    /// The first call's answer for `request`, when the permit owner's request
    /// ledger holds it; a conflict when the key names other content. Writes
    /// nothing, and the session's commit checks the permit's role again.
    ///
    /// Defaults to holding none. A store that wraps `PgStorage`'s sessions
    /// without forwarding this keeps the old refusal of a repeat.
    async fn replayed_request(
        &mut self,
        _request: &crate::RequestKey,
        _permit: &OwnerWritePermit,
    ) -> Result<Option<AuthorDerivedOutcome>, StorageError> {
        Ok(None)
    }

    /// Probe replay before Engine target admission, including Goal writes earlier in this session.
    async fn resolve_goal_replay(
        &mut self,
        req: GoalReplayRequest<'_, '_>,
        permit: &OwnerWritePermit,
    ) -> Result<Option<GoalReplayOutcome>, StorageError>;

    /// Set a Goal and queue its first version for `spaces`, in this session.
    async fn create_goal(
        &mut self,
        req: &CreateGoalAtomicRequest<'_>,
        spaces: &crate::WriteSpaces,
        permit: &OwnerWritePermit,
    ) -> Result<GoalWriteOutcome, StorageError>;

    /// Run one startup-registered host-state command on THIS transaction.
    ///
    /// The engine authorizes the destination owner and checks that every
    /// declared table is a [`crate::SpiiceContract::state_surfaces`] binding
    /// before this method is called. The backend then dispatches only to the
    /// participant registered at boot, on the same `Transaction` it already
    /// holds — no second pooled connection, no independent BEGIN/COMMIT, and
    /// no transaction handle is returned.
    ///
    /// # Errors
    ///
    /// `ConstraintViolation` when no participant is registered, when the
    /// command's participant id does not match, or when a declared table is
    /// not owned by that participant. Storage errors from the participant.
    async fn apply_host_state(
        &mut self,
        permit: &HostStateWritePermit,
        request: HostStateRequest,
    ) -> Result<HostStateReply, StorageError>;

    /// Hard-erase the whole series `request` selects, in THIS transaction.
    ///
    /// Only valid on a session from
    /// [`WriteSessionFactory::begin_series_erase`], as its first and only
    /// operation. The engine has authorized `permit` (Admin on the owner, or
    /// system authority) and resolved the named spiice's schemas; the backend
    /// expands the selection to whole series plus every series whose rows
    /// reference it, refuses anything outside the owner or those schemas, and
    /// erases. Blob objects are enqueued here and destroyed after
    /// [`Self::commit`].
    ///
    /// # Errors
    ///
    /// `Unavailable` from a backend without a physical erase path; storage
    /// faults, `Retryable` included.
    async fn erase_series(
        &mut self,
        permit: &OwnerWritePermit,
        request: &SeriesEraseRequest<'_>,
    ) -> Result<SeriesEraseOutcome, StorageError> {
        let _ = (permit, request);
        Err(StorageError::Unavailable(
            "this backend has no spiice-scoped erase".into(),
        ))
    }

    /// Finish the share of a private correction whose next version this
    /// session already ingested into the group's series: the sentences it
    /// introduced and their originals belong to that version from now on, the
    /// group has exactly the caller's sentences `join` names, and the private
    /// series is for the session's [`Self::erase_series`] to erase
    /// (`Proxiima.Decisions.joinOrder`).
    ///
    /// Only valid on a session from
    /// [`WriteSessionFactory::begin_series_erase`], with a permit the engine
    /// authorized to share with the group. Anything but
    /// [`ShareOutcome::Shared`] leaves the session to be dropped.
    ///
    /// # Errors
    ///
    /// `Unavailable` from a backend that does not implement it, which then
    /// refuses every share of a correction; storage faults, `Retryable`
    /// included.
    async fn join_correction(
        &mut self,
        permit: &OwnerWritePermit,
        join: CorrectionJoin<'_>,
    ) -> Result<ShareOutcome, StorageError> {
        let _ = (permit, join);
        Err(StorageError::Unavailable(
            "this backend joins no corrections".into(),
        ))
    }

    async fn commit(self: Box<Self>) -> Result<(), StorageError>;
}
