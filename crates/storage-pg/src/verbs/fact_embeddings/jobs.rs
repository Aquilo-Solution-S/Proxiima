use proxiima_core::storage_ports::{EmbeddingJobStatusCounts, OwnerWritePermit};
use proxiima_core::{
    EmbeddableEntityRef, EmbeddingJobClaim, EmbeddingJobDiagnostic, EmbeddingJobState,
    EmbeddingSpace, MemoryId, OwnerId, StorageError, check_diagnostic_unit_count,
};
use sqlx::{PgConnection, PgExecutor, PgPool};

use crate::error::map_err;
use crate::pg_enums::PgMemoryKind;

use super::ensure_nonnegative_limit;
use crate::sidecars::int_to_u64;

/// `Proxiima.Embeddings.claimEligible`. Claims span spaces in queue order: the
/// newest memory's jobs first, so what was just written does not wait for what an
/// import or a new model queued; of one memory in the order they were queued, the
/// space that searches read before the next one. Then the deferred jobs by their
/// `retry_position`, the longest deferred first. The UPDATE returns rows in plan
/// order, so the answer is ordered by an outer `SELECT`: a drain that groups the
/// claims starts the Owners in queue order whatever plan the UPDATE ran under.
///
/// One arm: `status = 'pending'`, minus failed-route Owners and exact
/// Owner/space pairs whose clients are blocked. Rides
/// `embedding_jobs_pending_claim_idx (retry_position NULLS FIRST, entity_id DESC, job_id)
/// WHERE status = 'pending'`. The `cardinality` arm keeps the blocked pairs a
/// hashed `SubPlan`: pulled up into an anti-join, they were scanned once per row
/// the claim walked past. Locked unclaimed rows release with the statement's
/// transaction. `claimed_at` is what makes a crashed drainer's row
/// recoverable ([`reclaim_stale_embedding_jobs`]); there is no
/// `next_attempt_at` column. Each claim also gets a fencing token so a
/// reclaimed worker cannot complete a successor's claim. The table's unique
/// `(owner_id, entity_id, model_id, dim)` key guarantees at most one job for
/// an entity in this space; callers never need an invocation-sized exclusion
/// list to prevent duplicate work.
///
/// A job names its entity by id alone. `entity` finds it as a live memory,
/// with its kind, or as a Goal version, which has none; a job of neither is
/// not claimed.
const CLAIM_EMBEDDING_JOBS_SQL: &str = "WITH claimed AS (
             SELECT job_id, entity_id
               FROM proxiima_core.embedding_jobs
              WHERE status = 'pending'
                AND owner_id <> ALL($2::uuid[])
                AND (cardinality($3::uuid[]) = 0 OR NOT EXISTS (
                    SELECT 1 FROM unnest($3::uuid[], $4::text[], $5::smallint[])
                        AS blocked(owner_id, model_id, dim)
                    WHERE blocked.owner_id = embedding_jobs.owner_id
                      AND blocked.model_id = embedding_jobs.model_id
                      AND blocked.dim = embedding_jobs.dim
                ))
              ORDER BY retry_position NULLS FIRST, entity_id DESC, job_id
              FOR UPDATE SKIP LOCKED
              LIMIT $1
         )
         , settled AS (
         UPDATE proxiima_core.embedding_jobs j
            SET status = 'processing',
                claimed_at = now(),
                claim_token = uuidv7()
           FROM claimed
          CROSS JOIN LATERAL (
                SELECT m.kind
                  FROM proxiima_core.live_memory m
                 WHERE m.t = claimed.entity_id
                UNION ALL
                SELECT NULL
                  FROM proxiima_core.live_goal g
                 WHERE g.t = claimed.entity_id
                ) AS entity,
                proxiima_core.owners o
          WHERE j.job_id = claimed.job_id
            AND o.owner_id = j.owner_id
        RETURNING j.job_id,
                  j.owner_id,
                  entity.kind AS entity_kind,
                  j.entity_id,
                  j.model_id,
                  j.dim,
                  j.claim_token,
                  j.retry_position
         )
         SELECT job_id, owner_id, entity_kind, entity_id, model_id, dim, claim_token,
                retry_position IS NOT NULL AS deferred
           FROM settled
          ORDER BY retry_position NULLS FIRST, entity_id DESC, job_id";

/// The claim statement, for EXPLAIN-based plan guards. Same cfg gate as
/// `search.rs`'s `*_sql_for_tests` exports.
#[cfg(any(test, feature = "testkit"))]
#[doc(hidden)]
#[must_use]
pub fn claim_embedding_jobs_sql_for_tests() -> &'static str {
    CLAIM_EMBEDDING_JOBS_SQL
}

/// `Proxiima.Embeddings.settleClaim`: the claims older than `$1` seconds that also
/// meet `$condition`, ended. An index condition on the partial
/// `embedding_jobs_processing_idx`. A job that somebody holds locked is skipped, so
/// nothing waits for it; a later pass ends its claim if that is stale then.
macro_rules! reclaim_stale_claims {
    ($condition:literal) => {
        concat!(
            "UPDATE proxiima_core.embedding_jobs j
                SET status = 'pending',
                    claimed_at = NULL,
                    claim_token = NULL
               FROM (SELECT job_id
                       FROM proxiima_core.embedding_jobs
                      WHERE status = 'processing'
                        AND claimed_at < now() - make_interval(secs => ($1::bigint)::double precision)
                        ",
            $condition,
            "
                        FOR UPDATE SKIP LOCKED) AS stale
              WHERE j.job_id = stale.job_id"
        )
    };
}
pub(super) use reclaim_stale_claims;

const RECLAIM_STALE_EMBEDDING_JOBS_SQL: &str = reclaim_stale_claims!("");

/// The reclaim statement, for EXPLAIN-based plan guards.
#[cfg(any(test, feature = "testkit"))]
#[doc(hidden)]
#[must_use]
pub fn reclaim_stale_embedding_jobs_sql_for_tests() -> &'static str {
    RECLAIM_STALE_EMBEDDING_JOBS_SQL
}

#[derive(sqlx::FromRow)]
struct EmbeddingJobClaimRow {
    job_id: uuid::Uuid,
    owner_id: uuid::Uuid,
    entity_kind: Option<PgMemoryKind>,
    entity_id: uuid::Uuid,
    model_id: String,
    dim: i16,
    claim_token: uuid::Uuid,
    deferred: bool,
}

impl TryFrom<EmbeddingJobClaimRow> for EmbeddingJobClaim {
    type Error = StorageError;

    fn try_from(row: EmbeddingJobClaimRow) -> Result<Self, StorageError> {
        Ok(Self {
            job_id: row.job_id,
            owner: OwnerId::new(row.owner_id),
            entity: super::embeddable_entity(row.entity_kind, row.entity_id),
            space: crate::pgvector::stored_space(row.model_id, row.dim)?,
            claim_token: row.claim_token,
            deferred: row.deferred,
        })
    }
}

/// The memory heads and, with `goals`, the current Goal versions of `owner`
/// with missing coverage in `space`, or only vectors of an earlier server, in id
/// order, as the caller's row security shows them. It shows the vector of a Goal only to who reads every Goal of
/// `owner`, so `goals` is for them alone.
/// `Proxiima.Embeddings.candidateMetadata`.
///
/// # Errors
///
/// Returns `ConstraintViolation` when `limit` is too large for
/// Postgres `bigint`, otherwise maps SQL failures through the shared
/// mapper.
pub async fn list_missing_embeddings<'e>(
    pool: impl PgExecutor<'e>,
    owner: &OwnerId,
    goals: bool,
    space: &EmbeddingSpace,
    limit: usize,
    non_embeddable_schemas: &[String],
) -> Result<Vec<EmbeddableEntityRef>, StorageError> {
    let owner_id = owner.into_inner();
    let limit = i64::try_from(limit)
        .map_err(|_| StorageError::ConstraintViolation("limit too large".into()))?;
    let every = Candidates {
        kinds: None,
        goals,
        without_job: false,
    };
    missing_embeddings(pool, owner_id, space, limit, non_embeddable_schemas, every).await
}

/// Which of an Owner's heads [`missing_embeddings`] looks at.
struct Candidates<'a> {
    /// The memory kinds, or `None` for every kind.
    kinds: Option<&'a [PgMemoryKind]>,
    goals: bool,
    /// Only the heads with no job in the space.
    without_job: bool,
}

async fn missing_embeddings<'e>(
    pool: impl PgExecutor<'e>,
    owner_id: uuid::Uuid,
    space: &EmbeddingSpace,
    limit: i64,
    non_embeddable_schemas: &[String],
    candidates: Candidates<'_>,
) -> Result<Vec<EmbeddableEntityRef>, StorageError> {
    // Chunks are memory rows. A second arm against a spiice chunk sidecar is a subset of
    // this anti-join and duplicates t.
    let rows: Vec<(uuid::Uuid, Option<PgMemoryKind>)> = sqlx::query_as(
        "SELECT e.t, e.kind
           FROM (
                SELECT m.t, m.kind
                  FROM proxiima_core.memory_head h
                  JOIN proxiima_core.live_memory m ON m.handle = h.handle AND m.t = h.t
                 WHERE m.owner_id = $1
                   AND NOT (m.schema_id = ANY($4::text[]))
                   AND ($7::text[] IS NULL OR m.kind::text = ANY($7))
                UNION ALL
                SELECT gh.t, NULL
                  FROM proxiima_core.goal_head gh
                 WHERE $8::boolean
                   AND gh.owner_id = $1
                   AND gh.forgotten_at IS NULL
                ) AS e
          WHERE NOT EXISTS (
                SELECT 1 FROM proxiima_core.embedding_heads eh
                 WHERE eh.entity_id = e.t AND eh.model_id = $2 AND eh.dim = $6
                   AND eh.passages_version = eh.embedding_version
            )
            AND (NOT $5::boolean OR NOT EXISTS (
                SELECT 1 FROM proxiima_core.embedding_jobs j
                 WHERE j.owner_id = $1
                   AND j.entity_id = e.t
                   AND j.model_id = $2
                   AND j.dim = $6
            ))
          ORDER BY e.t ASC
          LIMIT $3",
    )
    .bind(owner_id)
    .bind(space.model_id())
    .bind(limit)
    .bind(non_embeddable_schemas)
    .bind(candidates.without_job)
    .bind(crate::pgvector::Lane::of(space.dim()).width)
    .bind(candidates.kinds.map(PgMemoryKind::labels))
    .bind(candidates.goals)
    .fetch_all(pool)
    .await
    .map_err(map_err)?;
    Ok(rows
        .into_iter()
        .map(|(t, kind)| super::embeddable_entity(kind, t))
        .collect())
}

/// Atomically claim pending embedding jobs in queue order, across every
/// embedding space, skipping `skip_owners`' jobs.
///
/// Selects `status = 'pending'` rows, `FOR UPDATE SKIP LOCKED`, then sets
/// `processing` and stamps `claimed_at`. Each claim carries its own space: the
/// drainer routes the job's Owner and embeds only when that route still names
/// it. There is no `next_attempt_at`
/// column; a claim a drainer never finishes is recovered by
/// [`reclaim_stale_embedding_jobs`].
///
/// # Errors
///
/// Returns `ConstraintViolation` for negative limits, otherwise maps SQL
/// failures through the shared mapper.
pub async fn claim_pending_embedding_jobs<'e, E: PgExecutor<'e>>(
    pool: E,
    limit: i64,
    skip_owners: &[OwnerId],
    skip_owner_spaces: &[(OwnerId, EmbeddingSpace)],
) -> Result<Vec<EmbeddingJobClaim>, StorageError> {
    let limit = ensure_nonnegative_limit(limit)?;
    if limit == 0 {
        return Ok(Vec::new());
    }
    let skip_owner_ids: Vec<uuid::Uuid> = skip_owners
        .iter()
        .copied()
        .map(OwnerId::into_inner)
        .collect();
    let mut blocked_owners = Vec::with_capacity(skip_owner_spaces.len());
    let mut blocked_models = Vec::with_capacity(skip_owner_spaces.len());
    let mut blocked_dims = Vec::with_capacity(skip_owner_spaces.len());
    for (owner, space) in skip_owner_spaces {
        blocked_owners.push(owner.into_inner());
        blocked_models.push(space.model_id());
        blocked_dims.push(crate::pgvector::Lane::of(space.dim()).width);
    }
    let rows = sqlx::query_as::<_, EmbeddingJobClaimRow>(CLAIM_EMBEDDING_JOBS_SQL)
        .bind(limit)
        .bind(&skip_owner_ids)
        .bind(&blocked_owners)
        .bind(&blocked_models)
        .bind(&blocked_dims)
        .fetch_all(pool)
        .await
        .map_err(map_err)?;
    rows.into_iter().map(EmbeddingJobClaim::try_from).collect()
}

/// The predicate every claimed job's transition carries: the claim's token
/// while the job is still `processing`, under the owner, entity and space it
/// was claimed for. A successor claim, or a transfer of the memory while the
/// provider worked outside any transaction, leaves the statement touching
/// nothing, so a reclaimed drainer cannot settle another drainer's job.
/// Binds `$1..$6` through [`bind_claim_fence`], or names the six values.
macro_rules! claim_fence {
    () => {
        $crate::verbs::fact_embeddings::jobs::claim_fence!("$1", "$2", "$3", "$4", "$5", "$6")
    };
    ($job:literal, $token:literal, $owner:literal, $entity:literal, $model:literal, $dim:literal) => {
        concat!(
            "job_id = ",
            $job,
            " AND claim_token = ",
            $token,
            " AND status = 'processing' AND owner_id = ",
            $owner,
            " AND entity_id = ",
            $entity,
            " AND model_id = ",
            $model,
            " AND dim = ",
            $dim
        )
    };
}
pub(super) use claim_fence;

type PgQuery<'q> = sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments>;

/// The values [`claim_fence`] matches.
#[derive(Clone, Copy)]
pub(super) struct ClaimFence<'a> {
    pub(super) job_id: uuid::Uuid,
    pub(super) claim_token: uuid::Uuid,
    pub(super) owner: &'a OwnerId,
    pub(super) entity_id: uuid::Uuid,
    pub(super) space: &'a EmbeddingSpace,
}

impl<'a> From<&'a EmbeddingJobClaim> for ClaimFence<'a> {
    fn from(claim: &'a EmbeddingJobClaim) -> Self {
        Self {
            job_id: claim.job_id,
            claim_token: claim.claim_token,
            owner: &claim.owner,
            entity_id: claim.entity.entity_id(),
            space: &claim.space,
        }
    }
}

/// Bind `fence` to the placeholders of [`claim_fence`].
pub(super) fn bind_claim_fence<'q>(query: PgQuery<'q>, fence: ClaimFence<'q>) -> PgQuery<'q> {
    query
        .bind(fence.job_id)
        .bind(fence.claim_token)
        .bind(fence.owner.into_inner())
        .bind(fence.entity_id)
        .bind(fence.space.model_id())
        .bind(crate::pgvector::Lane::of(fence.space.dim()).width)
}

/// Lock the jobs `claims` still hold in the order [`delete_claimed_jobs`] locks
/// them, for statements that go through the claims, which come newest memory first.
async fn lock_claimed_jobs(
    pool: &mut PgConnection,
    claims: &[EmbeddingJobClaim],
) -> Result<(), StorageError> {
    let job_ids: Vec<uuid::Uuid> = claims.iter().map(|claim| claim.job_id).collect();
    let claim_tokens: Vec<uuid::Uuid> = claims.iter().map(|claim| claim.claim_token).collect();
    sqlx::query(
        "SELECT 1
           FROM proxiima_core.embedding_jobs j
           JOIN unnest($1::uuid[], $2::uuid[]) AS claim(job_id, claim_token)
             ON j.job_id = claim.job_id AND j.claim_token = claim.claim_token
          ORDER BY j.entity_id, j.model_id COLLATE \"C\", j.dim, j.job_id
            FOR UPDATE OF j",
    )
    .bind(&job_ids)
    .bind(&claim_tokens)
    .execute(pool)
    .await
    .map_err(map_err)?;
    Ok(())
}

/// Delete the jobs `fences` still hold, locked in canonical
/// `(entity_id, model_id, dim)` byte order, and count them.
pub(super) async fn delete_claimed_jobs(
    tx: &mut sqlx::PgConnection,
    fences: &[ClaimFence<'_>],
) -> Result<usize, StorageError> {
    if fences.is_empty() {
        return Ok(0);
    }
    let column = |value: fn(&ClaimFence<'_>) -> uuid::Uuid| -> Vec<uuid::Uuid> {
        fences.iter().map(value).collect()
    };
    let deleted = sqlx::query(
        concat!("WITH held AS (
             SELECT j.job_id
               FROM proxiima_core.embedding_jobs j
               JOIN unnest($1::uuid[], $2::uuid[], $3::uuid[], $4::uuid[], $5::text[], $6::smallint[])
                    AS c(job, token, owner, entity, model, width)
                 ON ", claim_fence!("c.job", "c.token", "c.owner", "c.entity", "c.model", "c.width"), "
              ORDER BY j.entity_id, j.model_id COLLATE \"C\", j.dim, j.job_id
              FOR UPDATE OF j
         )
         DELETE FROM proxiima_core.embedding_jobs j
          USING held
          WHERE j.job_id = held.job_id"),
    )
    .bind(column(|fence| fence.job_id))
    .bind(column(|fence| fence.claim_token))
    .bind(column(|fence| fence.owner.into_inner()))
    .bind(column(|fence| fence.entity_id))
    .bind(
        fences
            .iter()
            .map(|fence| fence.space.model_id())
            .collect::<Vec<_>>(),
    )
    .bind(
        fences
            .iter()
            .map(|fence| crate::pgvector::Lane::of(fence.space.dim()).width)
            .collect::<Vec<_>>(),
    )
    .execute(tx)
    .await
    .map_err(map_err)?;
    usize::try_from(deleted.rows_affected())
        .map_err(|error| StorageError::Internal(format!("deleted job count: {error}")))
}

/// A fenced statement that matched nothing: the claim was lost.
fn claim_held(rows_affected: u64) -> Result<(), StorageError> {
    if rows_affected == 0 {
        return Err(StorageError::Conflict(
            "embedding job claim is stale or no longer processing".into(),
        ));
    }
    Ok(())
}

/// How a claimed job leaves `processing` without a vector.
#[derive(Debug, Clone, Copy)]
enum ClaimExit {
    /// Attempted and failed for a retryable cause.
    Failed,
    /// The provider rejects the input for a permanent cause.
    FailedPermanent,
    /// Claimed but not attempted: claimable again at once, in its place.
    Released,
    /// Attempted and failed for a retryable cause: claimable again behind
    /// every job that was not, and those deferred before now.
    Deferred,
}

impl ClaimExit {
    const fn status(self) -> EmbeddingJobState {
        match self {
            Self::Failed => EmbeddingJobState::Failed { last_error: None },
            Self::FailedPermanent => EmbeddingJobState::FailedPermanent { last_error: None },
            Self::Released | Self::Deferred => EmbeddingJobState::Pending,
        }
    }

    /// Whether the job takes a new queue position.
    const fn requeues(self) -> bool {
        match self {
            Self::Deferred => true,
            Self::Failed | Self::FailedPermanent | Self::Released => false,
        }
    }
}

// `Proxiima.Embeddings.settleClaim`.
async fn exit_claim<'e, E: PgExecutor<'e>>(
    pool: E,
    claim: &EmbeddingJobClaim,
    exit: ClaimExit,
    error: &str,
) -> Result<(), StorageError> {
    let result = bind_claim_fence(
        sqlx::query(concat!(
            "UPDATE proxiima_core.embedding_jobs
                SET status = $7::proxiima_core.embedding_job_status,
                    claimed_at = NULL,
                    claim_token = NULL,
                    last_error = $8,
                    retry_position = CASE WHEN $9 THEN uuidv7() ELSE retry_position END
              WHERE ",
            claim_fence!()
        )),
        claim.into(),
    )
    .bind(exit.status())
    .bind(error)
    .bind(exit.requeues())
    .execute(pool)
    .await
    .map_err(map_err)?;
    claim_held(result.rows_affected())
}

/// Delete a completed embedding job, fenced by its claim.
/// `Proxiima.Embeddings.settleClaim`.
///
/// # Errors
///
/// Returns `Conflict` for a stale/non-processing claim; maps SQL failures
/// through the shared mapper.
pub async fn complete_embedding_job<'e, E: PgExecutor<'e>>(
    pool: E,
    claim: &EmbeddingJobClaim,
) -> Result<(), StorageError> {
    let result = bind_claim_fence(
        sqlx::query(concat!(
            "DELETE FROM proxiima_core.embedding_jobs WHERE ",
            claim_fence!()
        )),
        claim.into(),
    )
    .execute(pool)
    .await
    .map_err(map_err)?;
    claim_held(result.rows_affected())
}

/// Refresh the lease timestamp for token- and owner-matching processing claims.
/// `Proxiima.Embeddings.settleClaim`.
///
/// Missing claims are skipped rather than treated as a conflict: a batch
/// heartbeat includes claims that earlier steps may already have completed.
/// Claim-token fencing still prevents an old drainer from renewing or
/// mutating a successor claim. A job that somebody holds locked is skipped as
/// well, until the next beat: a renewal that waits for nobody cannot deadlock.
///
/// # Errors
///
/// Maps SQL failures through the shared mapper.
pub async fn renew_embedding_jobs<'e, E: PgExecutor<'e>>(
    pool: E,
    claims: &[EmbeddingJobClaim],
) -> Result<u64, StorageError> {
    if claims.is_empty() {
        return Ok(0);
    }
    let job_ids: Vec<uuid::Uuid> = claims.iter().map(|claim| claim.job_id).collect();
    let claim_tokens: Vec<uuid::Uuid> = claims.iter().map(|claim| claim.claim_token).collect();
    let owner_ids: Vec<uuid::Uuid> = claims
        .iter()
        .map(|claim| claim.owner.into_inner())
        .collect();
    let result = sqlx::query(
        "UPDATE proxiima_core.embedding_jobs j
            SET claimed_at = now()
           FROM (SELECT held.job_id
                   FROM proxiima_core.embedding_jobs held
                   JOIN unnest($1::uuid[], $2::uuid[], $3::uuid[])
                        AS claim(job_id, claim_token, owner_id)
                     ON held.job_id = claim.job_id
                    AND held.claim_token = claim.claim_token
                    AND held.owner_id = claim.owner_id
                  WHERE held.status = 'processing'
                    FOR UPDATE OF held SKIP LOCKED) AS held
          WHERE j.job_id = held.job_id",
    )
    .bind(&job_ids)
    .bind(&claim_tokens)
    .bind(&owner_ids)
    .execute(pool)
    .await
    .map_err(map_err)?;
    Ok(result.rows_affected())
}

/// Fail an attempted job for a retryable cause: `failed`, with `error`
/// kept on the row.
///
/// There is no attempt counter or `next_attempt_at`, so `failed` is the retry
/// dead-end that `reconcile_embeddings` lifts a memory out of — requeueing
/// here instead would spin a broken provider at the drain loop's interval with
/// nothing recording why. Permanent rejection uses
/// [`fail_embedding_job_permanently`]; a claimed-but-unattempted job uses
/// [`release_embedding_jobs_on_connection`].
///
/// # Errors
///
/// Returns `Conflict` for a stale/non-processing claim; maps SQL failures
/// through the shared mapper.
pub async fn fail_embedding_job<'e, E: PgExecutor<'e>>(
    pool: E,
    claim: &EmbeddingJobClaim,
    error: &str,
) -> Result<(), StorageError> {
    exit_claim(pool, claim, ClaimExit::Failed, error).await
}

/// Terminally fail a job whose input the provider rejects for a permanent
/// cause (e.g. over the embedding model's token limit): `failed_permanent`,
/// with `error` kept on the row.
///
/// The separate status — not a marker string inside `last_error` — is what
/// keeps `reconcile_embeddings` from cycling the job reject-retry forever:
/// its requeue arm names `failed` only.
///
/// `route_revision` is the revision of the route the claim was embedded
/// under. The update runs in one transaction that first admits it for the
/// claim's Owner under the shared route revision lock
/// ([`super::route_revision::admit_write_routes_tx`]), so a purge that
/// raised the Owner's minimum past it, however late, leaves the job
/// unfailed for the moved route to defer.
///
/// # Errors
///
/// [`StorageError::RouteRevisionStale`] when the Owner's minimum does not
/// admit `route_revision`, marking nothing; `Conflict` for a
/// stale/non-processing claim; maps SQL failures through the shared mapper.
pub async fn fail_embedding_job_permanently(
    pool: &PgPool,
    platform: &crate::PgPlatformScope,
    claim: &EmbeddingJobClaim,
    route_revision: Option<u64>,
    error: &str,
) -> Result<(), StorageError> {
    let mut tx = crate::platform_scope::begin_platform_transaction(pool, platform).await?;
    let result = async {
        let route = super::route_revision::admit_write_routes_tx(
            tx.as_mut(),
            &[(
                claim.owner,
                route_revision,
                std::slice::from_ref(&claim.space),
            )],
        )
        .await?;
        exit_claim(tx.as_mut(), claim, ClaimExit::FailedPermanent, error).await?;
        route.persist(tx.as_mut()).await
    }
    .await;
    crate::owner_scope::finish_transaction(tx, result).await
}

/// Return claimed-but-unattempted jobs to `pending`, keeping their queue
/// positions.
///
/// The drain uses this for jobs nothing reached the provider for. They are
/// immediately claimable again; `error` records why they were let go.
///
/// # Errors
///
/// Returns `Conflict` when any claim is stale/non-processing; maps SQL
/// failures through the shared mapper. The batch is atomic.
#[cfg(test)]
pub async fn release_embedding_jobs(
    pool: &PgPool,
    claims: &[EmbeddingJobClaim],
    error: &str,
) -> Result<(), StorageError> {
    let mut tx = pool.begin().await.map_err(map_err)?;
    release_embedding_jobs_on_connection(&mut tx, claims, error).await?;
    tx.commit().await.map_err(map_err)
}

/// # Errors
/// Returns storage errors from query execution or invalid stored data.
pub async fn release_embedding_jobs_on_connection(
    pool: &mut PgConnection,
    claims: &[EmbeddingJobClaim],
    error: &str,
) -> Result<(), StorageError> {
    exit_claims(pool, claims, ClaimExit::Released, error).await
}

/// Return attempted jobs the provider failed for a retryable cause to
/// `pending`, each at a new queue position behind every job that is not
/// deferred and those deferred before it, in claim order. `error` is kept on the row.
///
/// # Errors
///
/// Returns `Conflict` when any claim is stale/non-processing; maps SQL
/// failures through the shared mapper. The caller's transaction makes the
/// batch atomic.
pub async fn defer_embedding_jobs_on_connection(
    pool: &mut PgConnection,
    claims: &[EmbeddingJobClaim],
    error: &str,
) -> Result<(), StorageError> {
    exit_claims(pool, claims, ClaimExit::Deferred, error).await
}

async fn exit_claims(
    pool: &mut PgConnection,
    claims: &[EmbeddingJobClaim],
    exit: ClaimExit,
    error: &str,
) -> Result<(), StorageError> {
    lock_claimed_jobs(pool, claims).await?;
    for claim in claims {
        exit_claim(&mut *pool, claim, exit, error).await?;
    }
    Ok(())
}

/// Return `processing` jobs claimed more than `older_than_seconds` ago to
/// `pending`.
///
/// The one recovery path for a drainer that died holding a claim.
/// `embedding_job_processing_claim_chk` gives every `processing` row a
/// `claimed_at`, so the claim's age alone dates it.
///
/// # Errors
///
/// Returns `ConstraintViolation` for a non-positive window, otherwise maps
/// SQL failures through the shared mapper.
pub async fn reclaim_stale_embedding_jobs<'e, E: PgExecutor<'e>>(
    pool: E,
    older_than_seconds: i64,
) -> Result<u64, StorageError> {
    if older_than_seconds < 1 {
        return Err(StorageError::ConstraintViolation(
            "stale processing reclaim window must be positive".into(),
        ));
    }
    reclaim_stale_embedding_jobs_sqlx(pool, older_than_seconds)
        .await
        .map_err(map_err)
}

async fn reclaim_stale_embedding_jobs_sqlx<'e, E: PgExecutor<'e>>(
    pool: E,
    older_than_seconds: i64,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(RECLAIM_STALE_EMBEDDING_JOBS_SQL)
        .bind(older_than_seconds)
        .execute(pool)
        .await?;
    Ok(result.rows_affected())
}

/// Enqueue pending jobs for owner-scoped memories missing a current
/// embedding, at most `limit` in each of `spaces`, of the kinds up to the
/// permit's write limit: a job row follows its memory's kind under owner
/// RLS, so a readable row above the limit is skipped, not refused mid-batch.
/// The spaces are admitted for the permit's Owner as a write's are
/// ([`super::route_revision::admit_route_revision_tx`]), in one transaction.
///
/// # Errors
///
/// Returns `ConstraintViolation` for negative limits, `Internal` for spaces
/// routed for another Owner, [`StorageError::RouteRevisionStale`] below the
/// Owner's minimum route revision, otherwise maps SQL failures through the
/// shared mapper.
pub async fn enqueue_missing_embedding_jobs(
    pool: &PgPool,
    permit: &OwnerWritePermit,
    spaces: &proxiima_core::WriteSpaces,
    limit: i64,
    non_embeddable_schemas: &[String],
) -> Result<u64, StorageError> {
    let mut tx = crate::begin_owner_transaction(
        pool,
        crate::owner_scope::require_owner_scope(permit.owner_scope())?,
    )
    .await?;
    let result = async {
        let route =
            super::route_revision::admit_route_revision_tx(tx.as_mut(), permit.owner(), spaces)
                .await?;
        // The owner fence after the admission, in the module's lock order: an
        // enqueue admitted before the owner's erase waits for it and is then
        // refused, so no job of a removed owner comes back.
        crate::access::fences::lock_owner_fence_shared_tx(&mut tx, permit.owner()).await?;
        let mut enqueued = 0_u64;
        for space in spaces.spaces() {
            enqueued += enqueue_missing_embedding_jobs_on_connection(
                tx.as_mut(),
                permit,
                space,
                limit,
                non_embeddable_schemas,
            )
            .await?;
        }
        route.persist(tx.as_mut()).await?;
        Ok(enqueued)
    }
    .await;
    crate::write_wake::finish_enqueuing(tx, result, |count| *count > 0).await
}

async fn enqueue_missing_embedding_jobs_on_connection(
    pool: &mut PgConnection,
    permit: &OwnerWritePermit,
    space: &EmbeddingSpace,
    limit: i64,
    non_embeddable_schemas: &[String],
) -> Result<u64, StorageError> {
    let limit = ensure_nonnegative_limit(limit)?;
    if limit == 0 {
        return Ok(0);
    }
    let owner_id = permit.owner().into_inner();
    // Existing jobs are already accounted for, regardless of their status.
    // Exclude them before limiting so they cannot hide later missing work.
    let kinds = crate::verbs::forget::kinds_within(permit.authority().memory_limit());
    let candidates = Candidates {
        kinds: Some(&kinds),
        goals: crate::owner_scope::require_owner_scope(permit.owner_scope())?
            .goal_working_owners()
            .contains(permit.owner()),
        without_job: true,
    };
    let missing = missing_embeddings(
        &mut *pool,
        owner_id,
        space,
        limit,
        non_embeddable_schemas,
        candidates,
    )
    .await?;
    if missing.is_empty() {
        return Ok(0);
    }
    let entity_ids: Vec<uuid::Uuid> = missing
        .into_iter()
        .map(EmbeddableEntityRef::entity_id)
        .collect();
    let result = sqlx::query(
        "INSERT INTO proxiima_core.embedding_jobs (entity_id, model_id, dim, owner_id)
         SELECT t, $2, $4, $1
           FROM unnest($3::uuid[]) AS t
         ON CONFLICT (owner_id, entity_id, model_id, dim)
         DO NOTHING",
    )
    .bind(owner_id)
    .bind(space.model_id())
    .bind(&entity_ids)
    .bind(crate::pgvector::Lane::of(space.dim()).width)
    .execute(&mut *pool)
    .await
    .map_err(map_err)?;
    Ok(result.rows_affected())
}

/// Owner-scoped pending+failed embedding job counts in one round trip.
///
/// # Errors
///
/// Maps SQL failures through the shared mapper.
/// `Proxiima.Embeddings.backlogGroup`.
pub async fn count_embedding_job_status<'e>(
    pool: impl PgExecutor<'e>,
    owner: &OwnerId,
) -> Result<EmbeddingJobStatusCounts, StorageError> {
    let owner_id = owner.into_inner();
    let row: (i64, i64) = sqlx::query_as(
        "SELECT
             count(*) FILTER (WHERE status IN ('pending', 'processing')),
             count(*) FILTER (WHERE status IN ('failed', 'failed_permanent'))
           FROM proxiima_core.embedding_jobs
          WHERE owner_id = $1",
    )
    .bind(owner_id)
    .fetch_one(pool)
    .await
    .map_err(map_err)?;
    Ok(EmbeddingJobStatusCounts {
        pending: int_to_u64(row.0, "pending embedding job")?,
        failed: int_to_u64(row.1, "failed embedding job")?,
    })
}

/// One row per embedding job of `entities` for `owner`.
///
/// The job's memory must be visible to this transaction's owner row
/// security. A job whose memory the caller cannot read is absent, including
/// a forgotten admission and a kind the caller's read set does not cover.
/// Claim age is whole seconds of `now() - claimed_at` on the database
/// clock, and only for a `processing` job. An empty `entities` reads
/// nothing.
///
/// # Errors
///
/// [`StorageError::ConstraintViolation`] when `entities` names more than
/// [`proxiima_core::MAX_EMBEDDING_DIAGNOSTIC_UNITS`] memories. Storage
/// errors from the read, or a job row whose status or width is not one
/// this binary knows.
/// `Proxiima.Embeddings.diagnosticClaimAge`.
pub(crate) async fn embedding_job_diagnostics<'e>(
    pool: impl PgExecutor<'e>,
    owner: &OwnerId,
    entities: &[MemoryId],
) -> Result<Vec<EmbeddingJobDiagnostic>, StorageError> {
    check_diagnostic_unit_count(entities.len())?;
    if entities.is_empty() {
        return Ok(Vec::new());
    }
    let entity_ids: Vec<uuid::Uuid> = entities.iter().copied().map(MemoryId::into_inner).collect();
    let rows: Vec<EmbeddingJobDiagnosticRow> = sqlx::query_as(
        "SELECT j.job_id,
                j.entity_id,
                j.model_id,
                j.dim,
                j.status AS status,
                j.last_error,
                CASE WHEN j.status = 'processing'
                     THEN floor(extract(epoch FROM (now() - j.claimed_at)))::bigint
                END AS claim_age_seconds
           FROM proxiima_core.embedding_jobs j
           JOIN proxiima_core.live_memory m
             ON m.t = j.entity_id AND m.owner_id = j.owner_id
          WHERE j.owner_id = $1
            AND j.entity_id = ANY($2::uuid[])
          ORDER BY j.entity_id, j.model_id, j.dim",
    )
    .bind(owner.into_inner())
    .bind(&entity_ids)
    .fetch_all(pool)
    .await
    .map_err(map_err)?;
    rows.into_iter()
        .map(EmbeddingJobDiagnosticRow::into_diagnostic)
        .collect()
}

#[derive(Debug, sqlx::FromRow)]
struct EmbeddingJobDiagnosticRow {
    job_id: uuid::Uuid,
    entity_id: uuid::Uuid,
    model_id: String,
    dim: i16,
    status: EmbeddingJobState,
    last_error: Option<String>,
    claim_age_seconds: Option<i64>,
}

impl EmbeddingJobDiagnosticRow {
    fn into_diagnostic(self) -> Result<EmbeddingJobDiagnostic, StorageError> {
        let dim = u16::try_from(self.dim).map_err(|_| {
            StorageError::Internal(format!(
                "embedding job {} has a width that is not a lane",
                self.job_id
            ))
        })?;
        Ok(EmbeddingJobDiagnostic {
            job_id: self.job_id,
            entity_id: MemoryId::new(self.entity_id),
            model_id: self.model_id,
            dim,
            state: embedding_job_state(&self.status, self.claim_age_seconds, self.last_error)?,
        })
    }
}

// `Proxiima.Embeddings.diagnosticClaimAge`.
pub(crate) fn embedding_job_state(
    status: &EmbeddingJobState,
    claim_age_seconds: Option<i64>,
    last_error: Option<String>,
) -> Result<EmbeddingJobState, StorageError> {
    match status {
        EmbeddingJobState::Pending => Ok(EmbeddingJobState::Pending),
        EmbeddingJobState::Processing { .. } => {
            let seconds = claim_age_seconds.ok_or_else(|| {
                StorageError::Internal("processing embedding job has no claim age".into())
            })?;
            // Age comes from the database clock and is floored at zero.
            Ok(EmbeddingJobState::Processing {
                claim_age: time::Duration::seconds(seconds.max(0)),
            })
        }
        EmbeddingJobState::Failed { .. } => Ok(EmbeddingJobState::Failed { last_error }),
        EmbeddingJobState::FailedPermanent { .. } => {
            Ok(EmbeddingJobState::FailedPermanent { last_error })
        }
    }
}

#[cfg(test)]
mod diagnostic_state_tests {
    use super::embedding_job_state;
    use proxiima_core::EmbeddingJobState;
    use proxiima_core::StorageError;

    #[test]
    fn an_unknown_status_is_refused_at_the_label() {
        let err = "bogus"
            .parse::<EmbeddingJobState>()
            .expect_err("unknown status");
        assert!(err.to_string().contains("bogus"));
    }

    #[test]
    fn a_processing_job_without_a_claim_age_is_refused() {
        let err = embedding_job_state(
            &EmbeddingJobState::Processing {
                claim_age: time::Duration::ZERO,
            },
            None,
            None,
        )
        .expect_err("no age");
        assert!(matches!(err, StorageError::Internal(message) if message.contains("claim age")));
    }

    #[test]
    fn a_negative_claim_age_saturates_at_zero() {
        let state = embedding_job_state(
            &EmbeddingJobState::Processing {
                claim_age: time::Duration::ZERO,
            },
            Some(-3),
            None,
        )
        .expect("age");
        assert_eq!(
            state,
            EmbeddingJobState::Processing {
                claim_age: time::Duration::ZERO
            }
        );
    }

    #[test]
    fn claim_age_matches_ledger_vectors() {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../../../core/tests/ledger_vectors.json"))
                .expect("parse ledger vectors");
        for row in vectors["Proxiima.Embeddings.diagnosticClaimAge"]
            .as_array()
            .expect("diagnostic vectors")
        {
            let label = match row["in"][0].as_str().expect("job state") {
                "failedPermanent" => "failed_permanent",
                label => label,
            };
            let status: EmbeddingJobState = label.parse().expect("stored job status");
            let state = embedding_job_state(&status, Some(9), None).expect("claim age");
            assert_eq!(
                matches!(state, EmbeddingJobState::Processing { claim_age }
                    if claim_age == time::Duration::seconds(9)),
                row["out"].as_bool().expect("claim age presence")
            );
        }
    }

    #[test]
    fn pending_and_failed_carry_no_claim_age() {
        assert_eq!(
            embedding_job_state(&EmbeddingJobState::Pending, Some(9), None).expect("pending"),
            EmbeddingJobState::Pending
        );
        assert_eq!(
            embedding_job_state(
                &EmbeddingJobState::Failed { last_error: None },
                None,
                Some("provider refused".into())
            )
            .expect("failed"),
            EmbeddingJobState::Failed {
                last_error: Some("provider refused".into())
            }
        );
        assert_eq!(
            embedding_job_state(
                &EmbeddingJobState::FailedPermanent { last_error: None },
                None,
                None
            )
            .expect("permanent"),
            EmbeddingJobState::FailedPermanent { last_error: None }
        );
    }
}

/// Enqueue the durable embedding jobs of `entity_ids`, one per entity and
/// space, in the caller's transaction, so the job rows and the memory or Goal
/// rows land together or not at all.
///
/// Idempotent on the table's natural key `(owner_id, entity_id, model_id,
/// dim)`, which is why a replayed write and a re-enqueued deferral are both
/// free. The row records no kind, so every memory and Goal queues the same way.
///
/// # Errors
///
/// Maps SQL failures through the shared mapper.
/// `Proxiima.Embeddings.admissionOrder`.
pub(crate) async fn enqueue_embedding_jobs_in_tx<'s>(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    owner_id: uuid::Uuid,
    entity_ids: &[uuid::Uuid],
    spaces: impl IntoIterator<Item = &'s EmbeddingSpace>,
) -> Result<(), StorageError> {
    let (model_ids, dims): (Vec<&str>, Vec<i16>) = spaces
        .into_iter()
        .map(|space| {
            (
                space.model_id(),
                crate::pgvector::Lane::of(space.dim()).width,
            )
        })
        .unzip();
    if model_ids.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO proxiima_core.embedding_jobs (entity_id, model_id, dim, owner_id)
         SELECT entity_id, space.model_id, space.dim, $4
           FROM unnest($1::uuid[]) AS entity_id
          CROSS JOIN unnest($2::text[], $3::smallint[]) AS space(model_id, dim)
         ON CONFLICT (owner_id, entity_id, model_id, dim)
         DO NOTHING",
    )
    .bind(entity_ids)
    .bind(&model_ids)
    .bind(&dims)
    .bind(owner_id)
    .execute(&mut **tx)
    .await
    .map_err(map_err)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_claim_names_pending_only() {
        assert_eq!(
            CLAIM_EMBEDDING_JOBS_SQL
                .matches("status = 'pending'")
                .count(),
            1
        );
    }

    #[test]
    fn claim_needs_no_growing_entity_exclusion_parameter() {
        assert!(!CLAIM_EMBEDDING_JOBS_SQL.contains("ANY("));
        assert!(CLAIM_EMBEDDING_JOBS_SQL.contains("AS blocked(owner_id, model_id, dim)"));
        assert!(!CLAIM_EMBEDDING_JOBS_SQL.contains("blocked.entity_id"));
    }

    #[test]
    fn a_job_claim_names_its_space() {
        let claim = EmbeddingJobClaim {
            job_id: uuid::Uuid::from_u128(2),
            owner: OwnerId::from(proxiima_core::UserId::new(uuid::Uuid::from_u128(1))),
            entity: EmbeddableEntityRef::Goal(proxiima_core::GoalId::new(uuid::Uuid::from_u128(3))),
            space: EmbeddingSpace::new("model", proxiima_core::EmbeddingDim::D768),
            claim_token: uuid::Uuid::from_u128(4),
            deferred: false,
        };
        assert_eq!(claim.space.model_id(), "model");
    }
}
