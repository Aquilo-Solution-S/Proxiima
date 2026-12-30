pub use super::proof::EmbeddingWriteProof;

use crate::storage::{EmbeddingJobClaim, StorageError};
use crate::storage_ports::{OperatorMaintenanceProof, OwnerWritePermit};
use crate::{EmbeddableEntityRef, EmbeddingSpace, MemoryId, OwnerId, OwnerScope};

/// A conversation turn and the turns whose lines are shown around it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnAmongLines {
    pub turn: MemoryId,
    pub around: Vec<MemoryId>,
}

/// Two conversation turns and their cosine distance.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TurnsApart {
    pub turns: [MemoryId; 2],
    pub distance: f64,
}

#[async_trait::async_trait]
pub trait EmbeddingTextPort: Send + Sync {
    /// Host embedding drain, admitted by the engine's sealed maintenance proof.
    async fn load_embedding_texts_for_host(
        &self,
        items: &[(OwnerId, EmbeddableEntityRef)],
        non_embeddable_schemas: &[String],
        _proof: OperatorMaintenanceProof,
    ) -> Result<Vec<Option<String>>, StorageError> {
        self.load_embedding_texts(None, items, non_embeddable_schemas)
            .await
    }

    /// The text to embed for one memory or Goal version, or `None` when there
    /// is nothing to embed.
    ///
    /// `non_embeddable_schemas` are excluded exactly as in
    /// [`Self::list_missing_embeddings`]: a memory whose schema declared
    /// [`crate::spiice::EmbeddingRecipe::Never`] has no text to embed. A Goal
    /// always has: its title and text, whatever its schema declares and whether
    /// or not the list names it.
    /// The read applies the exclusion because a direct request by id
    /// bypasses the job queue. See `Proxiima.Embeddings.schemaEmbeddable`.
    /// Empty slice = exclude nothing.
    async fn load_embedding_text(
        &self,
        scope: Option<&OwnerScope>,
        owner: &OwnerId,
        entity: EmbeddableEntityRef,
        non_embeddable_schemas: &[String],
    ) -> Result<Option<String>, StorageError>;

    /// Batch counterpart of [`Self::load_embedding_text`].
    ///
    /// Output is aligned with `items`. `None` at an index is the same
    /// “nothing to embed” as the single-row method (missing row, owner
    /// mismatch, a memory's excluded schema, or no `embed_text` column).
    async fn load_embedding_texts(
        &self,
        scope: Option<&OwnerScope>,
        items: &[(OwnerId, EmbeddableEntityRef)],
        non_embeddable_schemas: &[String],
    ) -> Result<Vec<Option<String>>, StorageError>;

    /// The passage of each of `items` nearest to a question, by the vectors of
    /// `asked` that were asked of the item's owner. Absent are an item whose
    /// vectors `scope` does not read, one an earlier server embedded whole, and
    /// every item of a store that keeps no vectors itself.
    async fn nearest_passages(
        &self,
        _scope: Option<&OwnerScope>,
        _items: &[(OwnerId, EmbeddableEntityRef)],
        _asked: &[crate::embedding::AskedVector],
    ) -> Result<Vec<crate::embedding::NearestPassage>, StorageError> {
        Ok(Vec::new())
    }

    /// How far apart every two of `turns` are in meaning: a turn stands for the mean of
    /// its own vector and those of the lines around it, in the space of `asked` that was
    /// asked of their owner. A list for each space, since the distances of two models
    /// do not compare. Absent are a turn `scope` does not read, one without a vector of
    /// its own, and every turn of a store that keeps no vectors itself.
    async fn turns_apart(
        &self,
        _scope: Option<&OwnerScope>,
        _turns: &[TurnAmongLines],
        _asked: &[crate::embedding::AskedVector],
    ) -> Result<Vec<Vec<TurnsApart>>, StorageError> {
        Ok(Vec::new())
    }

    /// Live memory heads across layers and current Goal versions with no
    /// embedding head of the current cut in `space`, by id. Eligibility here
    /// uses schema metadata. The drain resolves the text. A `scope` that does not read
    /// every Goal of `owner` is told of none.
    ///
    /// `non_embeddable_schemas` excludes ids of memories that declined
    /// embeddings, and no Goal. An empty slice excludes nothing.
    async fn list_missing_embeddings(
        &self,
        scope: Option<&OwnerScope>,
        owner: &OwnerId,
        space: &EmbeddingSpace,
        limit: usize,
        non_embeddable_schemas: &[String],
    ) -> Result<Vec<EmbeddableEntityRef>, StorageError>;
}

/// One embedding version to write: the entity's vectors in text order, the
/// revision of the route whose client embedded them, and the proof that
/// authorizes the write.
#[derive(Debug, Clone, Copy)]
pub struct EmbeddingWrite<'a> {
    pub owner: &'a OwnerId,
    pub entity: EmbeddableEntityRef,
    pub vectors: &'a [crate::SpaceVector],
    /// Storage refuses the batch with [`StorageError::RouteRevisionStale`], writing
    /// nothing, when `owner`'s durable minimum route revision does not admit
    /// it ([`crate::revision_meets_floor`]): a model move purged the space
    /// while the vectors were being computed.
    pub route_revision: Option<u64>,
    pub proof: EmbeddingWriteProof,
}

#[async_trait::async_trait]
pub trait EmbeddingWritePort: Send + Sync {
    /// Write complete embedding versions, each in text order, in ONE
    /// transaction: either every write lands or none does. Each `vectors` must
    /// be nonempty and share one space; storage commits every chunk and head
    /// atomically. The outcomes align with `writes`. No two writes may name one
    /// entity and space: they would claim one version, which fails the batch.
    ///
    /// A write authorized by a queue claim also completes that claim in the
    /// same transaction, fenced on its token: a stale claim fails the whole
    /// batch with `Conflict` before anything is written, and a vector and its
    /// completed job never exist apart. See `Proxiima.Embeddings.publishChunks`.
    ///
    /// Public callers cannot forge `EmbeddingWriteProof`; route through
    /// engine embedding-write APIs instead.
    async fn insert_embeddings(
        &self,
        writes: &[EmbeddingWrite<'_>],
    ) -> Result<Vec<EmbeddingWriteOutcome>, StorageError>;

    /// One write of [`Self::insert_embeddings`].
    async fn insert_embedding(
        &self,
        owner: &OwnerId,
        entity: EmbeddableEntityRef,
        vectors: &[crate::SpaceVector],
        route_revision: Option<u64>,
        proof: EmbeddingWriteProof,
    ) -> Result<EmbeddingWriteOutcome, StorageError> {
        let outcomes = self
            .insert_embeddings(&[EmbeddingWrite {
                owner,
                entity,
                vectors,
                route_revision,
                proof,
            }])
            .await?;
        outcomes.into_iter().next().ok_or_else(|| {
            StorageError::Internal("a batch write of one embedding returned no outcome".to_owned())
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmbeddingWriteOutcome {
    pub embedding_version: i32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EmbeddingJobBacklog {
    pub pending: u64,
    pub processing: u64,
    pub failed: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EmbeddingOrphanCounts {
    pub embeddings: u64,
    pub heads: u64,
    pub jobs: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EmbeddingOrphanSweepOutcome {
    pub embeddings_deleted: u64,
    pub heads_deleted: u64,
    pub jobs_deleted: u64,
}

/// Recall over chunk vector rows in one sampled model and dimension stratum.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct EmbeddingRecallStratum {
    pub model_id: String,
    /// Width of the sampled space; the canary measures that width's index.
    pub dim: usize,
    pub sample_count: u64,
    pub exact_count: u64,
    pub ann_count: u64,
    pub overlap_count: u64,
    pub recall_at_k: f64,
    /// Lowest recall among the sampled owners in this space.
    pub minimum_recall_at_k: f64,
}

/// Recall over chunk vector rows in the sampled spaces.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct EmbeddingRecallCanary {
    /// Nonempty owner/model/dimension strata available at sampling time.
    pub available_strata: u64,
    /// The number of owner/model/dimension samples measured.
    pub sample_count: u64,
    pub k: u64,
    pub exact_count: u64,
    pub ann_count: u64,
    pub overlap_count: u64,
    pub recall_at_k: f64,
    /// Lowest per-sample recall, so one degraded owner cannot disappear in
    /// the aggregate average.
    pub minimum_recall_at_k: f64,
    /// Per-model/dimension measurements of the sampled owners. Sampling is
    /// partial when `sample_count < available_strata`.
    pub strata: Vec<EmbeddingRecallStratum>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct EmbeddingAnnObservability {
    pub embedding_rows: u64,
    pub embedding_head_rows: u64,
    pub embedding_job_rows: u64,
    pub embedding_table_bytes: u64,
    pub embedding_total_relation_bytes: u64,
    pub hnsw_index_bytes: u64,
    pub backlog: EmbeddingJobBacklog,
    pub stale_processing_jobs: u64,
    pub orphan_rows: EmbeddingOrphanCounts,
    pub recall_canary: Option<EmbeddingRecallCanary>,
}

#[async_trait::async_trait]
pub trait EmbeddingJobPort: Send + Sync {
    /// Claim up to `limit` pending jobs in queue order, across every
    /// space: the newest memory's first, those of one memory as they were queued,
    /// then the deferred, the longest deferred first. Skip entire Owners whose routes failed, and exact Owner/space
    /// pairs whose clients are paused or waiting. Each claim carries its space.
    async fn claim_pending_embedding_jobs(
        &self,
        limit: i64,
        skip_owners: &[crate::OwnerId],
        skip_owner_spaces: &[(crate::OwnerId, EmbeddingSpace)],
    ) -> Result<Vec<EmbeddingJobClaim>, StorageError>;

    async fn complete_embedding_job(&self, claim: &EmbeddingJobClaim) -> Result<(), StorageError>;

    /// Pay up to `limit` rows of the debt head changes left for the store's
    /// vector index ([`crate::storage_ports::VectorIndex`]).
    /// A store that keeps its vectors itself clears the rows. Returns how
    /// many were paid.
    async fn drain_vector_index_debt(&self, limit: i64) -> Result<u64, StorageError>;

    /// Refresh `claimed_at` for still-live, token-matching claims.
    ///
    /// Returns the number renewed. Missing rows are allowed: another step in
    /// the same drain may already have completed them. So are locked ones, until
    /// the next beat: a renewal waits for nobody. Every terminal write
    /// remains fenced by the claim token.
    async fn renew_embedding_jobs(&self, claims: &[EmbeddingJobClaim])
    -> Result<u64, StorageError>;

    /// Return `processing` jobs claimed more than `older_than_seconds` ago
    /// to `pending`, for every model. Returns the number reclaimed. A locked
    /// one is left to a later call.
    ///
    /// The one recovery path for a drainer that died holding a claim: the
    /// job's unique key blocks any re-enqueue, so nothing else can ever
    /// free the row. Runs at the head of every drain, not only at boot —
    /// a process restarted inside the stale window would otherwise leave
    /// its predecessor's claims `processing` until some later boot
    /// happens to land after the timeout.
    async fn reclaim_stale_embedding_jobs(
        &self,
        older_than_seconds: i64,
    ) -> Result<u64, StorageError>;

    /// Fail an attempted job for a retryable cause. The job holds `error`
    /// and waits for a reconciliation pass to requeue it.
    async fn fail_embedding_job(
        &self,
        claim: &EmbeddingJobClaim,
        error: &str,
    ) -> Result<(), StorageError>;

    /// Terminally fail a job whose input the embedding provider rejects for
    /// a cause retries cannot fix (e.g. text over the model's token limit).
    /// The job takes a distinct terminal status carrying `error`, and
    /// reconciliation must not resurrect it (the memory would just poison
    /// the queue again).
    ///
    /// `route_revision` is the revision of the route the claim was embedded
    /// under. The store checks it against the Owner's durable minimum route
    /// revision atomically with the update and refuses with
    /// [`StorageError::RouteRevisionStale`], failing nothing, when the
    /// minimum does not admit it ([`crate::revision_meets_floor`]).
    async fn fail_embedding_job_permanently(
        &self,
        claim: &EmbeddingJobClaim,
        route_revision: Option<u64>,
        error: &str,
    ) -> Result<(), StorageError>;

    /// Return claimed-but-unattempted jobs to `pending`, in their place in
    /// the queue.
    ///
    /// Used when nothing reached the provider for them: their client is
    /// backed off or paused, or an earlier call in their batch failed. The
    /// rows stay immediately claimable; `error` records why they were let go.
    async fn release_embedding_jobs(
        &self,
        claims: &[EmbeddingJobClaim],
        error: &str,
    ) -> Result<(), StorageError>;

    /// Return attempted jobs to `pending` behind every job that is not deferred
    /// and those deferred before them, and claim them as deferred from then on.
    ///
    /// Used when the provider failed them for a retryable cause. A job that
    /// fails on every attempt then waits its turn instead of holding the
    /// head of the queue, and there is no attempt count that would give up
    /// on healthy jobs during a long provider outage. Atomic for the batch.
    async fn defer_embedding_jobs(
        &self,
        claims: &[EmbeddingJobClaim],
        error: &str,
    ) -> Result<(), StorageError>;

    /// Owner-scoped backfill: enqueue jobs for embeddable memories and
    /// current Goal versions that have none, at most `limit` in each of
    /// `spaces`: the memory kinds up to the permit's write limit, and Goals
    /// where its scope works them.
    ///
    /// `spaces` are admitted as a write's are ([`crate::WriteSpaces`]): only
    /// for the permit's Owner, whose route named them, and only while that
    /// Owner's minimum route revision admits theirs.
    ///
    /// `non_embeddable_schemas` are excluded. Gating only the inline
    /// write path would be a half-measure — this is the call that would
    /// find every row that path deliberately skipped and enqueue it
    /// anyway. Empty slice = exclude nothing.
    async fn enqueue_missing_embedding_jobs(
        &self,
        permit: &OwnerWritePermit,
        spaces: &crate::WriteSpaces,
        limit: i64,
        non_embeddable_schemas: &[String],
    ) -> Result<u64, StorageError>;

    /// The owner's embedding jobs not yet embedded (`pending`, `processing`)
    /// and in a terminal state (`failed`, `failed_permanent`) — the backlog
    /// no drain clears on its own — in one read, surfaced on the readiness
    /// resource.
    async fn count_embedding_job_status(
        &self,
        scope: Option<&OwnerScope>,
        owner: &OwnerId,
    ) -> Result<EmbeddingJobStatusCounts, StorageError>;

    /// One row per embedding job of `entities` for `owner`.
    ///
    /// Not [`EmbeddingJobStatusCounts`]: each row is one job, and a
    /// processing job carries its claim age. `entities` is the memories
    /// the caller names; an empty list reads nothing. More than
    /// [`MAX_EMBEDDING_DIAGNOSTIC_UNITS`] is refused.
    ///
    /// # Errors
    ///
    /// [`StorageError::ConstraintViolation`] when `entities` is over the
    /// bound. Storage errors from the read.
    async fn embedding_job_diagnostics(
        &self,
        scope: Option<&OwnerScope>,
        owner: &OwnerId,
        entities: &[MemoryId],
    ) -> Result<Vec<EmbeddingJobDiagnostic>, StorageError>;
}

/// Owner-scoped pending and failed embedding job counts. See
/// [`EmbeddingJobPort::count_embedding_job_status`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EmbeddingJobStatusCounts {
    pub pending: u64,
    pub failed: u64,
}

/// Most memories one [`EmbeddingJobPort::embedding_job_diagnostics`] call names.
pub const MAX_EMBEDDING_DIAGNOSTIC_UNITS: usize =
    crate::ledger!(Proxiima.Embeddings.diagnosticsMax);

/// Refuse a diagnostics call that names more memories than
/// [`MAX_EMBEDDING_DIAGNOSTIC_UNITS`].
///
/// # Errors
///
/// [`StorageError::ConstraintViolation`] when `count` is over the bound.
pub fn check_diagnostic_unit_count(count: usize) -> Result<(), StorageError> {
    if count > MAX_EMBEDDING_DIAGNOSTIC_UNITS {
        return Err(StorageError::ConstraintViolation(format!(
            "at most {MAX_EMBEDDING_DIAGNOSTIC_UNITS} memories"
        )));
    }
    Ok(())
}

/// One embedding job of one memory.
///
/// Claim age exists only while the job is [`EmbeddingJobState::Processing`]:
/// the table allows `claimed_at` in that state alone. Coverage counters are
/// [`EmbeddingSpaceCoverage`], a different read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingJobDiagnostic {
    pub job_id: uuid::Uuid,
    pub entity_id: MemoryId,
    pub model_id: String,
    pub dim: u16,
    pub state: EmbeddingJobState,
}

/// Where one embedding job sits, and the claim age when it is claimed.
///
/// The Postgres column is `proxiima_core.embedding_job_status`. Associated
/// data is not stored in that enum: claim age and `last_error` are extra
/// columns, overlaid at the row boundary. [`std::fmt::Display`] /
/// [`std::str::FromStr`] / `sqlx` speak only the four labels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmbeddingJobState {
    Pending,
    /// `claim_age` is `now() - claimed_at` from the database clock at the
    /// read, saturated at zero.
    Processing {
        claim_age: time::Duration,
    },
    Failed {
        last_error: Option<String>,
    },
    FailedPermanent {
        last_error: Option<String>,
    },
}

impl EmbeddingJobState {
    /// The `proxiima_core.embedding_job_status` label this state occupies.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Processing { .. } => "processing",
            Self::Failed { .. } => "failed",
            Self::FailedPermanent { .. } => "failed_permanent",
        }
    }

    /// Discriminant only. Claim age is zero and `last_error` is `None`;
    /// overlay those from their columns at the row boundary.
    #[must_use]
    pub fn from_status_label(label: &str) -> Option<Self> {
        match label {
            "pending" => Some(Self::Pending),
            "processing" => Some(Self::Processing {
                claim_age: time::Duration::ZERO,
            }),
            "failed" => Some(Self::Failed { last_error: None }),
            "failed_permanent" => Some(Self::FailedPermanent { last_error: None }),
            _ => None,
        }
    }
}

impl std::fmt::Display for EmbeddingJobState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A label that is not one of `pending`, `processing`, `failed`,
/// `failed_permanent`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingJobStateParseError(String);

impl std::fmt::Display for EmbeddingJobStateParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unknown embedding job status {}", self.0)
    }
}

impl std::error::Error for EmbeddingJobStateParseError {}

impl std::str::FromStr for EmbeddingJobState {
    type Err = EmbeddingJobStateParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::from_status_label(raw).ok_or_else(|| EmbeddingJobStateParseError(raw.to_owned()))
    }
}

impl sqlx::Type<sqlx::Postgres> for EmbeddingJobState {
    fn type_info() -> sqlx::postgres::PgTypeInfo {
        sqlx::postgres::PgTypeInfo::with_name("proxiima_core.embedding_job_status")
    }
}

impl sqlx::Encode<'_, sqlx::Postgres> for EmbeddingJobState {
    fn encode_by_ref(
        &self,
        buf: &mut sqlx::postgres::PgArgumentBuffer,
    ) -> Result<sqlx::encode::IsNull, sqlx::error::BoxDynError> {
        <&str as sqlx::Encode<sqlx::Postgres>>::encode_by_ref(&self.as_str(), buf)
    }
}

impl sqlx::Decode<'_, sqlx::Postgres> for EmbeddingJobState {
    fn decode(value: sqlx::postgres::PgValueRef<'_>) -> Result<Self, sqlx::error::BoxDynError> {
        let label = <&str as sqlx::Decode<sqlx::Postgres>>::decode(value)?;
        Self::from_status_label(label)
            .ok_or_else(|| format!("unknown embedding job status {label}").into())
    }
}

/// Which memories and Goals a global embedding reconciliation scans.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EmbeddingReconcileScope {
    MissingOnly,
    IncludeStale,
    Since(time::OffsetDateTime),
}

/// Boot / Engine catch-up cap when the caller does not name a limit.
///
/// Process startup uses this. `maintain-embeddings` without `--limit`
/// is the operator full pass (`i64::MAX` at that CLI boundary only).
/// Storage refuses `limit: None`.
pub const EMBEDDING_RECONCILE_DEFAULT_LIMIT: i64 =
    crate::ledger!(Proxiima.Embeddings.reconcileDefaultLimit);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmbeddingReconcileOptions<'a> {
    pub space: &'a EmbeddingSpace,
    /// Reconcile only these Owners' memories and Goals; `None` is every Owner. The
    /// engine names the Owners whose route names `space`.
    pub owners: Option<&'a [crate::OwnerId]>,
    pub scope: EmbeddingReconcileScope,
    /// Required at the storage boundary. `None` is a constraint error.
    /// Engine `None` becomes [`EMBEDDING_RECONCILE_DEFAULT_LIMIT`]. It bounds
    /// selected candidates (`scanned` in the outcome), not the memories read
    /// to find them. See `Proxiima.Embeddings.reconcilePageSize`.
    pub limit: Option<i64>,
    /// The revision of the route that named `space` for `owners`. With
    /// `owners`, storage takes each Owner's route revision lock in the
    /// stale-claim reclaim and in each enqueue transaction, before either
    /// touches a job, and refuses the pass with
    /// [`StorageError::RouteRevisionStale`] when an Owner's durable minimum
    /// route revision does not admit it ([`crate::revision_meets_floor`]).
    pub route_revision: Option<u64>,
    /// Schema ids that declined a vector
    /// ([`crate::spiice::EmbeddingRecipe::Never`]), excluded from the scan.
    ///
    /// Reconcile is the global counterpart to the owner-scoped backfill,
    /// and it heals "no job exists" — precisely the state a
    /// non-embeddable schema is supposed to stay in. Empty slice =
    /// exclude nothing.
    pub non_embeddable_schemas: &'a [String],
}

/// One Owner's reconcile in the spaces its route names, in one transaction
/// ([`EmbeddingMaintenancePort::reconcile_owner_embeddings`]).
#[derive(Debug, Clone, Copy)]
pub struct OwnerReconcileOptions<'a> {
    pub owner: &'a crate::OwnerId,
    /// The route's spaces, `current` before `next`.
    pub spaces: &'a [EmbeddingSpace],
    pub scope: EmbeddingReconcileScope,
    /// Bounds the candidates across every space, as
    /// [`EmbeddingReconcileOptions::limit`] does in one. Required at the
    /// storage boundary.
    pub limit: Option<i64>,
    /// The revision of the route that named `spaces`.
    pub route_revision: Option<u64>,
    pub non_embeddable_schemas: &'a [String],
    pub open_writes: OpenWrites,
}

/// What an Owner's reconcile does while writes of the Owner hold its route
/// revision lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenWrites {
    /// Wait until they end.
    Wait,
    /// Queue nothing and answer [`crate::StorageError::Retryable`]: a drain's
    /// catch-up holds no other Owner's jobs back behind an open write.
    Skip,
}

/// The writes an Owner owes a catch-up for: each stored a memory or a Goal
/// version through a route that named no space (`Proxiima.Embeddings.catchUpOwed`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingCatchUp {
    pub owner: crate::OwnerId,
    /// The committed writes read, which a settle clears and no other.
    pub writes: Vec<uuid::Uuid>,
}

/// Where a traversal of the catch-ups continues: after an Owner, and only
/// through the newest catch-up stored when the traversal began. The
/// traversal moves through Owners in increasing id order and ends on a short
/// page, so it ends however many catch-ups are recorded meanwhile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatchUpCursor {
    pub after: crate::OwnerId,
    pub until: uuid::Uuid,
}

/// One page of a catch-up traversal.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EmbeddingCatchUps {
    pub owed: Vec<EmbeddingCatchUp>,
    /// The newest catch-up the traversal covers: the cursor's, or the newest
    /// stored when it began; `None` when none was stored.
    pub until: Option<uuid::Uuid>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EmbeddingReconcileOutcome {
    pub scanned: u64,
    pub enqueued: u64,
    pub skipped: u64,
}

/// Outcome of a bounded reconciliation pass ([`EmbeddingMaintenancePort::reconcile_embeddings_until`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconcileUntilOutcome {
    /// Every transaction completed normally and settled cleanly, so the caller
    /// may continue with any remaining groups or pages.
    Settled(EmbeddingReconcileOutcome),
    /// The pass stopped early on the caller's stop signal or deadline
    /// (including a deadline-derived PostgreSQL `transaction_timeout` armed
    /// ahead of the wall-clock deadline to leave cleanup reserve), and every
    /// started transaction settled cleanly with no database locks remaining.
    /// Callers must end the bounded pass without opening further transactions.
    Stopped(EmbeddingReconcileOutcome),
    /// A started write transaction was disconnected before PostgreSQL confirmed
    /// settlement (for example a client deadline firing mid-statement, an
    /// unconfirmed `ROLLBACK`, or a deadline/transport error after `COMMIT` was
    /// sent), so PostgreSQL may still hold that transaction's locks. Callers
    /// must not acknowledge quiescence or start dependent drain loops as though
    /// the pass had settled.
    Unsettled(EmbeddingReconcileOutcome),
}

impl ReconcileUntilOutcome {
    /// Confirmed counts from transactions that completed before stopping.
    #[must_use]
    pub const fn counts(self) -> EmbeddingReconcileOutcome {
        match self {
            Self::Settled(outcome) | Self::Stopped(outcome) | Self::Unsettled(outcome) => outcome,
        }
    }

    /// True when the pass stopped early on stop or deadline after confirming
    /// settlement, so the caller must not start further transactions in the
    /// same bounded pass.
    #[must_use]
    pub const fn is_stopped(self) -> bool {
        matches!(self, Self::Stopped(_))
    }

    /// True when a started write transaction ended without confirmed
    /// settlement from PostgreSQL.
    #[must_use]
    pub const fn is_unsettled(self) -> bool {
        matches!(self, Self::Unsettled(_))
    }
}

/// Outcome of a bounded owner-page read
/// ([`EmbeddingMaintenancePort::embedding_owner_page_until`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnerPageUntilOutcome {
    /// The read transaction settled cleanly and produced the next page of
    /// owners (`Vec::new()` means no further owners remain).
    Settled(Vec<crate::OwnerId>),
    /// Stop or deadline cut the page read short and PostgreSQL confirmed
    /// rollback or backend exit (or no transaction started), so no database
    /// locks remain held, but more owners may still remain unread.
    Stopped,
    /// The connection was discarded before PostgreSQL confirmed abort or
    /// rollback of the owner-page transaction, so PostgreSQL may still hold
    /// that transaction's locks. Callers must not acknowledge quiescence as
    /// though the pass had settled.
    Unsettled,
}

/// Outcome of a bounded route-floor read
/// ([`EmbeddingMaintenancePort::embedding_route_min_revisions_until`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteFloorsUntilOutcome {
    /// The read transaction settled cleanly and produced the durable minimum
    /// route revision of each requested owner that has one.
    Settled(std::collections::HashMap<crate::OwnerId, u64>),
    /// Stop or deadline cut the floor read short and PostgreSQL confirmed
    /// rollback or backend exit (or no transaction started).
    Stopped,
    /// The connection was discarded before PostgreSQL confirmed abort or
    /// rollback of the floor-read transaction.
    Unsettled,
}

/// One Owner's embedding state in one space.
///
/// `embedded` and `failed_permanent_heads` are disjoint parts of the
/// `embeddable` heads; every other count is over every row of the Owner in
/// the space, superseded versions included.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EmbeddingSpaceCounts {
    /// The Owner's current memories and Goals under an embeddable schema —
    /// what reconcile and backfill cover. The same number in every space.
    pub embeddable: u64,
    /// Of those, the ones with a vector in this space.
    pub embedded: u64,
    /// Of those, the ones with no vector in this space whose job here
    /// failed permanently: inputs the space's provider refuses.
    pub failed_permanent_heads: u64,
    /// Every embedding head the Owner has in this space, superseded
    /// versions included: on a host index, the store's record of the
    /// vectors the index holds.
    pub heads: u64,
    /// Every vector row the Owner has in this space, superseded versions
    /// included. Zero for a store whose vectors live in a host index.
    pub vectors: u64,
    /// The host index writes and deletes the store still owes for the
    /// Owner in this space, staged publications included, and the owner
    /// moves it owes for the Owner's heads here. Zero for a store whose
    /// vectors live in its own database. Readiness waits for it: a head
    /// whose move into the Owner the index has not been told about yet is
    /// not found by the Owner's semantic search.
    pub vector_index_debt: u64,
    /// Every job of the Owner in this space, by status, superseded versions
    /// included.
    pub pending: u64,
    pub processing: u64,
    pub failed: u64,
    pub failed_permanent: u64,
}

impl EmbeddingSpaceCounts {
    /// Whether every embeddable memory and Goal has a vector in this space,
    /// and the Owner's search finds the memories': no host index debt is left
    /// unpaid (`vector_index_debt == 0`). A `Next` space for which this holds
    /// is ready for a cutover that leaves no memory without semantic search.
    #[must_use]
    pub const fn every_head_embedded(&self) -> bool {
        self.embedded == self.embeddable && self.vector_index_debt == 0
    }

    /// Whether every embeddable memory and Goal is embedded in this space or
    /// refused by its provider, with no host index debt left unpaid
    /// (`vector_index_debt == 0`). It holds while
    /// `failed_permanent_heads > 0`, so a cutover on it drops semantic
    /// search for the refused memories, which may have had a vector in the
    /// old space: promote on it only when that loss is accepted, otherwise
    /// on [`Self::every_head_embedded`].
    #[must_use]
    pub const fn covers_every_head(&self) -> bool {
        self.embedded.saturating_add(self.failed_permanent_heads) == self.embeddable
            && self.vector_index_debt == 0
    }

    /// Whether the Owner has nothing left in this space: no head, vector,
    /// job or index debt. An `Unrouted` space is purged once this holds.
    #[must_use]
    pub const fn is_cleared(&self) -> bool {
        self.heads == 0
            && self.vectors == 0
            && self.vector_index_debt == 0
            && self.pending == 0
            && self.processing == 0
            && self.failed == 0
            && self.failed_permanent == 0
    }
}

/// What the route makes of a space an Owner has embedding state in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbeddingSpaceRole {
    /// Embedded inline and searched.
    Current,
    /// Queued for every write while the Owner moves to it; not searched.
    Next,
    /// Named by neither: left over from an earlier route, until purged.
    Unrouted,
}

/// One row of [`crate::Engine::embedding_coverage`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingSpaceCoverage {
    pub space: EmbeddingSpace,
    pub role: EmbeddingSpaceRole,
    pub counts: EmbeddingSpaceCounts,
}

/// Rows a purge deleted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EmbeddingPurgeOutcome {
    pub vectors: u64,
    pub heads: u64,
    pub jobs: u64,
}

impl std::ops::AddAssign for EmbeddingPurgeOutcome {
    fn add_assign(&mut self, other: Self) {
        self.vectors += other.vectors;
        self.heads += other.heads;
        self.jobs += other.jobs;
    }
}

/// One batch of [`crate::Engine::purge_embedding_spaces`]: what it deleted,
/// and whether another call may delete more. A `processing` job the batch
/// kept is not counted as more: it is purged once its drain settles it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EmbeddingPurgeBatch {
    pub deleted: EmbeddingPurgeOutcome,
    /// A count reached the batch size, so rows may be left.
    pub more: bool,
}

/// What a model-move call at an exact route revision did
/// (`Proxiima.Embeddings.exactRevision`): its answer at that revision, or
/// nothing, because the Owner's route has moved past it.
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AtRevision<T> {
    /// The route was at the revision, and the call acted at it.
    Done(T),
    /// The router answers a later revision, or a fence, purge or write
    /// recorded one as the Owner's minimum: the transaction that found it
    /// wrote nothing. A reconcile's earlier transactions keep the jobs they
    /// queued, which the drain embeds only while their revision is admitted.
    RouteMoved,
}

impl<T> AtRevision<T> {
    /// The answer at the revision, or `None` once the route moved past it.
    pub fn done(self) -> Option<T> {
        match self {
            Self::Done(value) => Some(value),
            Self::RouteMoved => None,
        }
    }
}

/// Which sweep a [`ReconcileCursor`] position belongs to: one Owner's scan of
/// one space in one scope.
type SweepKey = (OwnerId, EmbeddingSpace, EmbeddingReconcileScope);

/// Where each bounded reconcile sweep has settled to, per Owner, embedding
/// space and scope, so that a later pass resumes after it instead of reading
/// the same memories and Goals again. A position covers only a contiguous prefix in
/// which every candidate was enqueued, and a sweep that reaches the end of
/// its range starts again at the first one: the cursor promises each
/// memory and Goal a turn, not that one sweep sees every change behind it. The caller
/// holds it in memory across passes; a new one starts every sweep at the
/// first one, as a process restart does.
#[derive(Debug, Default)]
pub struct ReconcileCursor(std::sync::Mutex<std::collections::HashMap<SweepKey, uuid::Uuid>>);

impl ReconcileCursor {
    /// The memory or Goal key after which `owner`'s sweep of `space` in `scope`
    /// resumes, if one has settled past any.
    #[must_use]
    pub fn after(
        &self,
        owner: &OwnerId,
        space: &EmbeddingSpace,
        scope: EmbeddingReconcileScope,
    ) -> Option<uuid::Uuid> {
        self.lock().get(&(*owner, space.clone(), scope)).copied()
    }

    /// Record that `owners`' sweeps of `space` in `scope` have settled every
    /// memory up to `key`. A position never moves back.
    pub fn advance(
        &self,
        owners: &[OwnerId],
        space: &EmbeddingSpace,
        scope: EmbeddingReconcileScope,
        key: uuid::Uuid,
    ) {
        let mut map = self.lock();
        for owner in owners {
            let after = map.entry((*owner, space.clone(), scope)).or_insert(key);
            *after = (*after).max(key);
        }
    }

    /// Start `owners`' sweeps of `space` in `scope` again at the first
    /// memory: they reached the end of their range.
    pub fn restart(
        &self,
        owners: &[OwnerId],
        space: &EmbeddingSpace,
        scope: EmbeddingReconcileScope,
    ) {
        let mut map = self.lock();
        for owner in owners {
            map.remove(&(*owner, space.clone(), scope));
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, std::collections::HashMap<SweepKey, uuid::Uuid>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// A PostgreSQL backend that ran a reconcile transaction: the instance it
/// ran on (`pg_postmaster_start_time()`, `pg_control_system()`'s system
/// identifier, `pg_control_checkpoint()`'s timeline) and the backend as
/// `pg_stat_activity` names it there (a reused `pid` has another
/// `backend_start`). Absence from another instance's `pg_stat_activity` says
/// nothing about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconcileBackend {
    pub pid: i32,
    pub backend_start: time::OffsetDateTime,
    pub postmaster_start: time::OffsetDateTime,
    pub system_identifier: i64,
    pub timeline_id: i32,
}

/// What a probe of a [`ReconcileBackend`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconcileBackendProbe {
    /// Its instance no longer shows it: its transaction ended and its locks
    /// are released.
    Gone,
    /// Its instance still shows it.
    Running,
    /// The probe reached another instance or timeline, which cannot tell.
    OtherInstance,
}

/// The backends whose reconcile transactions ended without PostgreSQL
/// confirming that they settled, so they may still hold locks. Storage
/// records a backend when it opens a transaction on it and removes it once
/// PostgreSQL confirms the transaction settled; the holder ends what is left
/// ([`EmbeddingMaintenancePort::end_reconcile_backend`]) before it treats the
/// pass as settled.
#[derive(Debug, Clone, Default)]
pub struct UnsettledBackends(std::sync::Arc<std::sync::Mutex<Vec<ReconcileBackend>>>);

impl UnsettledBackends {
    /// Record `backend` as running a transaction not yet confirmed settled.
    pub fn record(&self, backend: ReconcileBackend) {
        let mut backends = self.lock();
        if !backends.contains(&backend) {
            backends.push(backend);
        }
    }

    /// Remove `backend`: its transaction settled, or it was seen to end.
    pub fn settle(&self, backend: &ReconcileBackend) {
        self.lock().retain(|recorded| recorded != backend);
    }

    /// The backends still to be seen ended, oldest first.
    #[must_use]
    pub fn pending(&self) -> Vec<ReconcileBackend> {
        self.lock().clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<ReconcileBackend>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Cooperative stop handle shared between owner-route streaming and per-page
/// storage transactions.
///
/// Backed by a latched `watch` channel and an optional wall-clock deadline:
/// [`Self::is_stopped`] is a pure read that never touches any waker,
/// [`Self::wait`] clones its own receiver so concurrent waiters never strand
/// one another, and [`Self::remaining`] / [`Self::deadline`] expose the
/// attached deadline budget so storage can bound transaction-local
/// `transaction_timeout` and unconfirmed commit waits. A deadline from
/// [`Self::with_deadline_from_arm`] is shared by every clone and stays unset
/// until [`Self::arm_deadline_from_arm`], so time spent opening the
/// transaction does not spend it. Drive an arbitrary stop future with
/// [`Self::drive`] or [`Self::drive_with_deadline`] so one owner polls the
/// trigger and flips the latch.
#[derive(Debug, Clone)]
pub struct ReconcileStop {
    rx: Option<tokio::sync::watch::Receiver<bool>>,
    deadline: Option<tokio::time::Instant>,
    /// `budget` measured at [`Self::arm_deadline_from_arm`], `None` until then
    /// and after [`Self::suspend_deadline_from_arm`].
    from_arm: Option<std::sync::Arc<std::sync::Mutex<FromArmDeadline>>>,
    unsettled: Option<UnsettledBackends>,
}

#[derive(Debug)]
struct FromArmDeadline {
    budget: std::time::Duration,
    at: Option<tokio::time::Instant>,
}

/// The trigger side of a [`ReconcileStop`].
#[derive(Debug)]
pub struct ReconcileStopSender {
    tx: tokio::sync::watch::Sender<bool>,
}

impl ReconcileStopSender {
    /// Latch the stop handle so every current and future [`ReconcileStop::wait`]
    /// resolves and every [`ReconcileStop::is_stopped`] returns `true`.
    pub fn stop(&self) {
        let _ = self.tx.send(true);
    }
}

impl ReconcileStop {
    /// A stop handle that never triggers.
    #[must_use]
    pub const fn never() -> Self {
        Self {
            rx: None,
            deadline: None,
            from_arm: None,
            unsettled: None,
        }
    }

    /// Create a `(sender, stop)` pair backed by a latched cancellation channel.
    #[must_use]
    pub fn channel() -> (ReconcileStopSender, Self) {
        let (tx, rx) = tokio::sync::watch::channel(false);
        (
            ReconcileStopSender { tx },
            Self {
                rx: Some(rx),
                deadline: None,
                from_arm: None,
                unsettled: None,
            },
        )
    }

    /// Attach a wall-clock deadline to this stop handle.
    ///
    /// Replaces a budget from [`Self::with_deadline_from_arm`]. Not `const`:
    /// clearing that budget drops a mutex, which constant evaluation cannot.
    #[must_use]
    pub fn with_deadline(mut self, deadline: tokio::time::Instant) -> Self {
        self.deadline = Some(deadline);
        self.from_arm = None;
        self
    }

    /// A deadline of `budget` measured when the transaction arms, shared with
    /// every clone. It is unset until [`Self::arm_deadline_from_arm`], and
    /// [`Self::suspend_deadline_from_arm`] clears it until the next arm, so
    /// opening the connection does not spend it. Replaces a deadline from
    /// [`Self::with_deadline`].
    #[must_use]
    pub fn with_deadline_from_arm(mut self, budget: std::time::Duration) -> Self {
        self.deadline = None;
        self.from_arm = Some(std::sync::Arc::new(std::sync::Mutex::new(
            FromArmDeadline { budget, at: None },
        )));
        self
    }

    /// Clear a from-arm deadline until the next [`Self::arm_deadline_from_arm`].
    /// A handle with no from-arm budget is unchanged.
    pub fn suspend_deadline_from_arm(&self) {
        let Some(from_arm) = &self.from_arm else {
            return;
        };
        from_arm
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .at = None;
    }

    /// Set the from-arm deadline to `budget` from now. A handle with no
    /// from-arm budget is unchanged. [`Self::wait`] reads the deadline when
    /// it starts, so arm before the statement that must honor it.
    pub fn arm_deadline_from_arm(&self) {
        let Some(from_arm) = &self.from_arm else {
            return;
        };
        let mut slot = from_arm
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.at = Some(tokio::time::Instant::now() + slot.budget);
    }

    /// The attached wall-clock deadline, if any.
    #[must_use]
    pub fn deadline(&self) -> Option<tokio::time::Instant> {
        if let Some(from_arm) = &self.from_arm {
            return from_arm
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .at;
        }
        self.deadline
    }

    /// Attach the record of backends whose transactions storage opens under
    /// this handle and has not yet confirmed settled.
    #[must_use]
    pub fn with_unsettled(mut self, unsettled: UnsettledBackends) -> Self {
        self.unsettled = Some(unsettled);
        self
    }

    /// The attached record of unsettled backends, if any.
    #[must_use]
    pub const fn unsettled(&self) -> Option<&UnsettledBackends> {
        self.unsettled.as_ref()
    }

    /// Remaining wall-clock budget before the attached deadline, or `None`
    /// when no deadline is set.
    #[must_use]
    pub fn remaining(&self) -> Option<std::time::Duration> {
        self.deadline()
            .map(|deadline| deadline.saturating_duration_since(tokio::time::Instant::now()))
    }

    /// Whether an attached wall-clock deadline has expired. Always `false` when
    /// no deadline is attached.
    #[must_use]
    pub fn deadline_expired(&self) -> bool {
        self.deadline()
            .is_some_and(|deadline| tokio::time::Instant::now() >= deadline)
    }

    /// Drive `stop_fut` alongside `work(stop)` on the caller's task: when
    /// `stop_fut` resolves, the handle latches so `work` interrupts pending
    /// waits and opens no new transactions while letting any already-admitted
    /// write settle; when `work` finishes first, `stop_fut` is dropped at once.
    pub async fn drive<StopFut, WorkFut, T>(
        stop_fut: StopFut,
        work: impl FnOnce(Self) -> WorkFut,
    ) -> T
    where
        StopFut: std::future::Future<Output = ()>,
        WorkFut: std::future::Future<Output = T>,
    {
        Self::drive_with_deadline(stop_fut, None, work).await
    }

    /// [`Self::drive`] with an optional wall-clock `deadline` attached to the
    /// handle and raced against `stop_fut` so both route waits and admitted
    /// PostgreSQL transactions honor the remaining budget.
    pub async fn drive_with_deadline<StopFut, WorkFut, T>(
        stop_fut: StopFut,
        deadline: Option<tokio::time::Instant>,
        work: impl FnOnce(Self) -> WorkFut,
    ) -> T
    where
        StopFut: std::future::Future<Output = ()>,
        WorkFut: std::future::Future<Output = T>,
    {
        let (tx, stop) = Self::channel();
        let stop = match deadline {
            Some(deadline) => stop.with_deadline(deadline),
            None => stop,
        };
        let mut driver = std::pin::pin!(async move {
            match deadline {
                Some(deadline) => {
                    tokio::select! {
                        biased;
                        () = stop_fut => {}
                        () = tokio::time::sleep_until(deadline) => {}
                    }
                }
                None => stop_fut.await,
            }
            tx.stop();
        });
        let mut driver_done = false;
        let mut work = std::pin::pin!(work(stop));
        std::future::poll_fn(|cx| {
            if !driver_done && driver.as_mut().poll(cx).is_ready() {
                driver_done = true;
            }
            work.as_mut().poll(cx)
        })
        .await
    }

    /// Non-blocking check whether the stop signal has latched or its deadline
    /// has expired. Never touches any waiter's waker.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.rx.as_ref().is_some_and(|rx| *rx.borrow()) || self.deadline_expired()
    }

    /// Await the stop latch or deadline on an independent receiver clone so
    /// concurrent callers and [`Self::is_stopped`] checks can never strand one
    /// another.
    pub async fn wait(&self) {
        if self.is_stopped() {
            return;
        }
        let channel_wait = async {
            let Some(rx) = &self.rx else {
                return std::future::pending::<()>().await;
            };
            let mut rx = rx.clone();
            loop {
                if *rx.borrow_and_update() {
                    return;
                }
                if rx.changed().await.is_err() {
                    if *rx.borrow() {
                        return;
                    }
                    return std::future::pending().await;
                }
            }
        };
        match self.deadline() {
            Some(deadline) => {
                tokio::select! {
                    biased;
                    () = channel_wait => {}
                    () = tokio::time::sleep_until(deadline) => {}
                }
            }
            None => channel_wait.await,
        }
    }
}

#[async_trait::async_trait]
pub trait EmbeddingMaintenancePort: Send + Sync {
    async fn embedding_ann_observability(
        &self,
        policy: crate::EmbeddingRuntimePolicy,
        proof: OperatorMaintenanceProof,
    ) -> Result<EmbeddingAnnObservability, StorageError>;

    async fn sweep_orphan_embedding_rows(
        &self,
        proof: OperatorMaintenanceProof,
    ) -> Result<EmbeddingOrphanSweepOutcome, StorageError>;

    /// Enqueue durable jobs for metadata-eligible Memory heads in the chosen
    /// scope and space. Idempotent. Requeues retryable failures, preserves
    /// pending jobs and live claims, and reclaims expired leases. The drain
    /// resolves text. See
    /// `Proxiima.Embeddings.candidateMetadata` and `Proxiima.Embeddings.reconcileJob`.
    async fn reconcile_embeddings(
        &self,
        options: EmbeddingReconcileOptions<'_>,
        policy: crate::EmbeddingRuntimePolicy,
        proof: OperatorMaintenanceProof,
    ) -> Result<EmbeddingReconcileOutcome, StorageError>;

    /// [`Self::reconcile_embeddings`] with a cooperative [`ReconcileStop`]
    /// checked during connection acquisition, transaction setup, and before
    /// admitting each write transaction, honoring any attached wall-clock
    /// deadline so an adapter cannot silently outlive cancellation or start
    /// writes after `stop` latches. Each named Owner's scan resumes after
    /// `cursor` and advances it as its pages commit.
    async fn reconcile_embeddings_until(
        &self,
        options: EmbeddingReconcileOptions<'_>,
        policy: crate::EmbeddingRuntimePolicy,
        stop: &ReconcileStop,
        cursor: &ReconcileCursor,
        proof: OperatorMaintenanceProof,
    ) -> Result<ReconcileUntilOutcome, StorageError>;

    /// End `backend` with `pg_terminate_backend` if its instance still shows
    /// it, and answer what `pg_stat_activity` shows after: only
    /// [`ReconcileBackendProbe::Gone`] settles a reconcile transaction
    /// PostgreSQL did not confirm.
    async fn end_reconcile_backend(
        &self,
        backend: &ReconcileBackend,
        proof: OperatorMaintenanceProof,
    ) -> Result<ReconcileBackendProbe, StorageError>;

    /// Up to `limit` Owners after `after`, in a stable order: the engine
    /// pages every Owner to route it before reconciling.
    async fn embedding_owner_page(
        &self,
        after: Option<crate::OwnerId>,
        limit: i64,
        proof: OperatorMaintenanceProof,
    ) -> Result<Vec<crate::OwnerId>, StorageError>;

    /// [`Self::embedding_owner_page`] with a cooperative [`ReconcileStop`]
    /// honoring the stop signal and optional wall-clock deadline, reporting
    /// [`OwnerPageUntilOutcome::Unsettled`] whenever the connection is
    /// discarded before PostgreSQL confirms abort or rollback.
    async fn embedding_owner_page_until(
        &self,
        after: Option<crate::OwnerId>,
        limit: i64,
        stop: &ReconcileStop,
        proof: OperatorMaintenanceProof,
    ) -> Result<OwnerPageUntilOutcome, StorageError>;

    /// `owner`'s state in every space it has vectors or jobs in, and in
    /// each of `spaces`, ordered by space.
    ///
    /// `route_revision` is the revision of the route that named `spaces`.
    /// The counts are read in one transaction under `owner`'s route revision
    /// lock held shared, after checking `route_revision` against `owner`'s
    /// durable minimum: a purge that raised the minimum past it before the
    /// read refuses the read as [`StorageError::RouteRevisionStale`], and one
    /// that comes later waits until the read ends.
    async fn embedding_coverage(
        &self,
        owner: &crate::OwnerId,
        spaces: &[EmbeddingSpace],
        non_embeddable_schemas: &[String],
        route_revision: Option<u64>,
        proof: OperatorMaintenanceProof,
    ) -> Result<Vec<(EmbeddingSpace, EmbeddingSpaceCounts)>, StorageError>;

    /// `owner`'s reconcile in every space of `options`, in one transaction
    /// that commits whole or enqueues nothing. It takes `owner`'s route
    /// revision lock exclusively, before any row, and refuses with
    /// [`StorageError::RouteRevisionStale`], writing nothing, when the
    /// durable minimum does not admit `route_revision`: a host's publication
    /// of a newer revision raised it (`Proxiima.Embeddings.nothing_written_after_a_publication`).
    /// Then, while the limit lasts, it reclaims `owner`'s stale claims in each
    /// space it reaches and enqueues its missing jobs there, the spaces in
    /// order sharing the limit. With no limit or no space it only checks.
    async fn reconcile_owner_embeddings(
        &self,
        options: OwnerReconcileOptions<'_>,
        policy: crate::EmbeddingRuntimePolicy,
        proof: OperatorMaintenanceProof,
    ) -> Result<EmbeddingReconcileOutcome, StorageError>;

    /// Delete up to `limit` rows per table of `owner`'s vectors, heads and
    /// jobs in spaces outside `keep`. A `processing` job stays: its drain
    /// completes it as stale, and deleting it would fail that drain.
    ///
    /// `route_revision` is the revision of the route that named `keep`. The
    /// batch runs in one transaction, which commits whole or deletes nothing.
    /// It first takes `owner`'s route revision lock exclusively, so it waits
    /// for every write transaction admitted under an older revision, then
    /// refuses with [`StorageError::RouteRevisionStale`], deleting nothing,
    /// when `owner`'s durable minimum route revision does not admit
    /// `route_revision` ([`crate::revision_meets_floor`]), and otherwise
    /// raises that minimum to `route_revision` before it deletes.
    async fn purge_embedding_spaces(
        &self,
        owner: &crate::OwnerId,
        keep: &[EmbeddingSpace],
        limit: i64,
        route_revision: Option<u64>,
        proof: OperatorMaintenanceProof,
    ) -> Result<EmbeddingPurgeOutcome, StorageError>;

    /// The committed catch-ups of the Owners after the cursor's, through its
    /// `until`, in id order, up to `limit` writes; without a cursor, from the
    /// first Owner through the newest stored now
    /// (`Proxiima.Embeddings.catchUpOwed`). Each write that stored a memory
    /// or a Goal through a route naming no space recorded one in its own transaction,
    /// when its engine has a router ([`crate::WriteSpaces::owes_catch_up`]).
    async fn embedding_catch_ups(
        &self,
        cursor: Option<CatchUpCursor>,
        limit: i64,
        proof: OperatorMaintenanceProof,
    ) -> Result<EmbeddingCatchUps, StorageError>;

    /// Clear the catch-up writes `catch_up` read, once the reconcile after
    /// that read covered what they stored. A write recorded since stays owed.
    async fn settle_embedding_catch_up(
        &self,
        catch_up: &EmbeddingCatchUp,
        proof: OperatorMaintenanceProof,
    ) -> Result<(), StorageError>;

    /// Raise `owner`'s durable minimum route revision to `min_revision`, and
    /// answer it. It never lowers, and every replica sharing the store reads
    /// it. The raise takes `owner`'s route revision lock exclusively, so it
    /// returns only after every write transaction that took the lock shared
    /// before it has committed or rolled back, on any replica. `routed`, the
    /// spaces of the route read at `min_revision`, are routed again: a space
    /// a purge retired and `routed` names is no longer retired, so a schema
    /// evolution queues successors in it.
    ///
    /// # Errors
    ///
    /// [`StorageError::RouteRevisionStale`], raising nothing, when the
    /// minimum read under that lock is already above `min_revision`: a fence
    /// never answers a route older than the minimum.
    async fn advance_embedding_route_revision(
        &self,
        owner: &OwnerId,
        min_revision: u64,
        routed: &[EmbeddingSpace],
        proof: OperatorMaintenanceProof,
    ) -> Result<u64, StorageError>;

    /// The durable minimum route revision of each of `owners` that has one.
    /// An Owner without an entry has no minimum.
    async fn embedding_route_min_revisions(
        &self,
        owners: &[OwnerId],
        proof: OperatorMaintenanceProof,
    ) -> Result<std::collections::HashMap<OwnerId, u64>, StorageError>;

    /// [`Self::embedding_route_min_revisions`] with a cooperative
    /// [`ReconcileStop`] honoring the stop signal and optional wall-clock
    /// deadline, reporting [`RouteFloorsUntilOutcome::Unsettled`] whenever the
    /// connection is discarded before PostgreSQL confirms abort or rollback.
    async fn embedding_route_min_revisions_until(
        &self,
        owners: &[OwnerId],
        stop: &ReconcileStop,
        proof: OperatorMaintenanceProof,
    ) -> Result<RouteFloorsUntilOutcome, StorageError> {
        if owners.is_empty() {
            return Ok(RouteFloorsUntilOutcome::Settled(
                std::collections::HashMap::new(),
            ));
        }
        if stop.is_stopped() || stop.deadline_expired() {
            return Ok(RouteFloorsUntilOutcome::Stopped);
        }
        tokio::select! {
            biased;
            () = stop.wait() => Ok(RouteFloorsUntilOutcome::Stopped),
            floors = self.embedding_route_min_revisions(owners, proof) => {
                floors.map(RouteFloorsUntilOutcome::Settled)
            }
        }
    }
}

#[cfg(test)]
mod reconcile_stop_tests {
    use super::ReconcileStop;
    use std::time::Duration;

    #[tokio::test]
    async fn is_stopped_never_strands_concurrent_waiters() {
        let (sender, stop) = ReconcileStop::channel();
        let waiter_a = tokio::spawn({
            let stop = stop.clone();
            async move {
                stop.wait().await;
            }
        });
        let waiter_b = tokio::spawn({
            let stop = stop.clone();
            async move {
                stop.wait().await;
            }
        });
        tokio::task::yield_now().await;
        // Polling `is_stopped` from another task must not overwrite or lose
        // either concurrent waiter's waker.
        for _ in 0..5 {
            assert!(!stop.is_stopped());
            tokio::task::yield_now().await;
        }
        assert!(!waiter_a.is_finished() && !waiter_b.is_finished());

        sender.stop();
        assert!(stop.is_stopped());
        tokio::time::timeout(Duration::from_secs(2), async {
            waiter_a.await.expect("waiter A woke");
            waiter_b.await.expect("waiter B woke");
        })
        .await
        .expect("both concurrent waiters woke promptly");
    }

    #[tokio::test]
    async fn drive_latches_stop_while_in_flight_work_settles() {
        let trigger = tokio::sync::Notify::new();
        let trigger_ref = &trigger;
        let settled = ReconcileStop::drive(trigger.notified(), |stop| async move {
            assert!(!stop.is_stopped());
            trigger_ref.notify_one();
            stop.wait().await;
            assert!(stop.is_stopped());
            42
        })
        .await;
        assert_eq!(settled, 42);
    }

    /// Clones share one from-arm deadline, and it stays unset until armed.
    #[test]
    fn a_deadline_from_arm_is_shared_until_the_transaction_arms() {
        let (_sender, stop) = ReconcileStop::channel();
        let stop = stop.with_deadline_from_arm(Duration::from_secs(1));
        let clone = stop.clone();
        assert_eq!(stop.deadline(), None);
        assert_eq!(clone.deadline(), None);
        stop.arm_deadline_from_arm();
        let armed = stop.deadline().expect("armed");
        assert_eq!(clone.deadline(), Some(armed));
        stop.suspend_deadline_from_arm();
        assert_eq!(stop.deadline(), None);
        assert_eq!(clone.deadline(), None);
    }
}

#[cfg(test)]
mod space_counts_tests {
    use super::EmbeddingSpaceCounts;

    /// A live head whose job failed permanently leaves the space without its
    /// vector: it covers every head but does not embed every head.
    #[test]
    fn a_refused_head_covers_without_embedding() {
        let refused = EmbeddingSpaceCounts {
            embeddable: 1,
            embedded: 0,
            failed_permanent_heads: 1,
            ..EmbeddingSpaceCounts::default()
        };
        assert!(refused.covers_every_head());
        assert!(!refused.every_head_embedded());

        let embedded = EmbeddingSpaceCounts {
            embeddable: 1,
            embedded: 1,
            ..EmbeddingSpaceCounts::default()
        };
        assert!(embedded.covers_every_head());
        assert!(embedded.every_head_embedded());
    }
}
