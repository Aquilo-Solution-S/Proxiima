//! Per-Owner embedding state by space: the coverage report a host reads
//! before flipping a moving route, and the purge that drops the spaces a
//! route no longer names.

use proxiima_core::{
    EmbeddingPurgeOutcome, EmbeddingSpace, EmbeddingSpaceCounts, OwnerId, StorageError,
};
use sqlx::{Postgres, Transaction};

use crate::error::map_err;

use super::ensure_nonnegative_limit;
use crate::sidecars::int_to_u64;

/// The spaces an Owner's route names now, with the registry's per-schema
/// veto: what a hydrate or a transfer queues a memory for.
///
/// The engine resolves the route; storage holds neither the router nor the
/// registry.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RouteSpaces<'a> {
    pub(crate) spaces: &'a proxiima_core::WriteSpaces,
    pub(crate) non_embeddable_schemas: &'a [String],
}

/// `$5` is whether the store pays its vectors into a host index: only then
/// is `vector_index_debt` a remote obligation, so only then does it name a
/// space and count. A pgvector store's triggers write debt rows too, which
/// owe nothing. A debt row counts for `$1` when it names `$1` or a head `$1`
/// holds now: a delete still owed for a source Owner keeps that Owner on the
/// row when the key later moves, and the index finds the moved head under
/// `$1` only once that row is paid.
///
/// `heads` are the current versions of the Owner's memories and of its Goals.
/// For a memory it names the Owner on the series head as on its version. The
/// counts are those of the version's condition alone for every store that
/// keeps the series contract, a head and its versions having one owner
/// (`Proxiima.Identity.seriesContract`). With the Owner on the version alone,
/// plans measured on a store with uneven owners walked every series head and
/// probed `memory` for each.
///
/// `owed` reads those two kinds of row apart; a row that is both may be read
/// twice and is counted once. `OFFSET 0` keeps the second one's lookup a
/// subquery of its own, which the measured plans ran by
/// `vector_index_debt`'s primary key for each head; it does not force an
/// index.
///
/// The Owner's minimum route revision is read in the same statement as the
/// counts, so both come from one snapshot: under `READ COMMITTED` a check in
/// an earlier statement could pass a minimum that a write committing between
/// the two statements raised, with the counts showing that write's job in a
/// space the checked route does not name. Every row carries the minimum, and
/// one row with no space carries it when the Owner has no space at all.
const EMBEDDING_COVERAGE_SQL: &str = "
WITH floor AS (
     SELECT current_setting('transaction_isolation') = 'read committed' AS read_committed,
            (SELECT r.min_revision
               FROM proxiima_core.embedding_route_revisions r
              WHERE r.owner_id = $1) AS min_revision
 ),
 heads AS MATERIALIZED (
     SELECT m.t
       FROM proxiima_core.memory_head mh
       JOIN proxiima_core.live_memory m ON m.handle = mh.handle AND m.t = mh.t
      WHERE m.owner_id = $1
        AND mh.owner_id = $1
        AND mh.schema_id <> ALL($2::text[])
     UNION ALL
     SELECT gh.t
       FROM proxiima_core.goal_head gh
      WHERE gh.owner_id = $1
        AND gh.forgotten_at IS NULL
 ),
 owed AS MATERIALIZED (
     SELECT d.entity_id, d.model_id, d.dim
       FROM proxiima_core.vector_index_debt d
      WHERE $5::boolean
        AND d.owner_id = $1
     UNION
     SELECT d.entity_id, d.model_id, d.dim
       FROM proxiima_core.embedding_heads eh
      CROSS JOIN LATERAL (
            SELECT x.entity_id, x.model_id, x.dim
              FROM proxiima_core.vector_index_debt x
             WHERE x.entity_id = eh.entity_id
               AND x.model_id = eh.model_id
               AND x.dim = eh.dim
            OFFSET 0) d
      WHERE $5::boolean
        AND eh.owner_id = $1
 ),
 spaces AS (
     SELECT DISTINCT e.model_id, e.dim
       FROM proxiima_core.embeddings e
      WHERE e.owner_id = $1
     UNION
     SELECT DISTINCT h.model_id, h.dim
       FROM proxiima_core.embedding_heads h
      WHERE h.owner_id = $1
     UNION
     SELECT DISTINCT j.model_id, j.dim
       FROM proxiima_core.embedding_jobs j
      WHERE j.owner_id = $1
     UNION
     SELECT DISTINCT o.model_id, o.dim
       FROM owed o
     UNION
     SELECT r.model_id, r.dim
       FROM unnest($3::text[], $4::smallint[]) AS r(model_id, dim)
 ),
 counts AS (
 SELECT s.model_id,
        s.dim,
        (SELECT count(*) FROM heads)::bigint AS embeddable,
        (SELECT count(*)
           FROM heads h
          WHERE EXISTS (
                SELECT 1 FROM proxiima_core.embedding_heads eh
                 WHERE eh.entity_id = h.t
                   AND eh.model_id = s.model_id
                   AND eh.dim = s.dim))::bigint AS embedded,
        (SELECT count(*)
           FROM heads h
          WHERE NOT EXISTS (
                SELECT 1 FROM proxiima_core.embedding_heads eh
                 WHERE eh.entity_id = h.t
                   AND eh.model_id = s.model_id
                   AND eh.dim = s.dim)
            AND EXISTS (
                SELECT 1 FROM proxiima_core.embedding_jobs fj
                 WHERE fj.owner_id = $1
                   AND fj.entity_id = h.t
                   AND fj.model_id = s.model_id
                   AND fj.dim = s.dim
                   AND fj.status = 'failed_permanent'))::bigint AS failed_permanent_heads,
        (SELECT count(*)
           FROM proxiima_core.embedding_heads eh
          WHERE eh.owner_id = $1
            AND eh.model_id = s.model_id
            AND eh.dim = s.dim)::bigint AS heads,
        (SELECT count(*)
           FROM proxiima_core.embeddings e
          WHERE e.owner_id = $1
            AND e.model_id = s.model_id
            AND e.dim = s.dim)::bigint AS vectors,
        (SELECT count(*)
           FROM owed o
          WHERE o.model_id = s.model_id
            AND o.dim = s.dim)::bigint AS vector_index_debt,
        j.pending,
        j.processing,
        j.failed,
        j.failed_permanent
   FROM spaces s
  CROSS JOIN LATERAL (
     SELECT count(*) FILTER (WHERE status = 'pending')::bigint AS pending,
            count(*) FILTER (WHERE status = 'processing')::bigint AS processing,
            count(*) FILTER (WHERE status = 'failed')::bigint AS failed,
            count(*) FILTER (WHERE status = 'failed_permanent')::bigint AS failed_permanent
       FROM proxiima_core.embedding_jobs
      WHERE owner_id = $1
        AND model_id = s.model_id
        AND dim = s.dim
 ) j
 )
 SELECT f.read_committed, f.min_revision, c.*
   FROM floor f
   LEFT JOIN counts c ON true
  ORDER BY c.model_id, c.dim";

/// The coverage statement, for the plan test that explains it.
#[cfg(any(test, feature = "testkit"))]
#[doc(hidden)]
#[must_use]
pub fn embedding_coverage_sql_for_tests() -> &'static str {
    EMBEDDING_COVERAGE_SQL
}

/// One row of [`EMBEDDING_COVERAGE_SQL`]: the Owner's minimum and, unless
/// the Owner has no space, one space's counts.
#[derive(sqlx::FromRow)]
struct CoverageRow {
    read_committed: bool,
    min_revision: Option<i64>,
    model_id: Option<String>,
    dim: Option<i16>,
    #[sqlx(flatten)]
    counts: CoverageCounts,
}

#[derive(sqlx::FromRow)]
struct CoverageCounts {
    embeddable: Option<i64>,
    embedded: Option<i64>,
    failed_permanent_heads: Option<i64>,
    heads: Option<i64>,
    vectors: Option<i64>,
    vector_index_debt: Option<i64>,
    pending: Option<i64>,
    processing: Option<i64>,
    failed: Option<i64>,
    failed_permanent: Option<i64>,
}

impl CoverageCounts {
    fn parse(self) -> Result<EmbeddingSpaceCounts, StorageError> {
        let count = |value: Option<i64>, what: &str| int_to_u64(value.unwrap_or(0), what);
        Ok(EmbeddingSpaceCounts {
            embeddable: count(self.embeddable, "embeddable")?,
            embedded: count(self.embedded, "embedded")?,
            failed_permanent_heads: count(self.failed_permanent_heads, "failed permanent head")?,
            heads: count(self.heads, "head")?,
            vectors: count(self.vectors, "vector")?,
            vector_index_debt: count(self.vector_index_debt, "vector index debt")?,
            pending: count(self.pending, "pending job")?,
            processing: count(self.processing, "processing job")?,
            failed: count(self.failed, "failed job")?,
            failed_permanent: count(self.failed_permanent, "failed permanent job")?,
        })
    }
}

/// `owner`'s embedding state in every space it has vectors, heads, jobs or
/// (on a host index, `vectors`) index debt in, and in each of `spaces`, the
/// spaces of a route read at `route_revision`: read under `owner`'s route
/// revision lock and owner fence held shared, so no purge runs while it
/// reads, in one statement with the minimum it checks `route_revision`
/// against, so no write that raised the minimum shows in counts checked
/// below it. A removed owner is refused at the fence.
///
/// # Errors
///
/// [`StorageError::RouteRevisionStale`] when `owner`'s minimum does not admit
/// `route_revision`; maps SQL failures through the shared mapper; `Internal`
/// for a stored width with no lane.
pub(crate) async fn embedding_coverage(
    pool: &sqlx::PgPool,
    platform: &crate::PgPlatformScope,
    vectors: &crate::vector_index::StoreVectors,
    owner: &OwnerId,
    spaces: &[EmbeddingSpace],
    non_embeddable_schemas: &[String],
    route_revision: Option<u64>,
) -> Result<Vec<(EmbeddingSpace, EmbeddingSpaceCounts)>, StorageError> {
    let host_index = match vectors {
        crate::vector_index::StoreVectors::Local => false,
        crate::vector_index::StoreVectors::Remote(_) => true,
    };
    let (models, dims) = space_columns(spaces);
    let mut tx = crate::platform_scope::begin_platform_transaction(pool, platform).await?;
    let result = async {
        super::route_revision::hold_route_revision_tx(tx.as_mut(), owner).await?;
        // The owner fence, after the route revision lock as in a purge: it
        // refuses a removed owner, whom every route step answers as done
        // (`Proxiima.ErasureExport.removedOwnerOrder`).
        crate::access::fences::lock_owner_fence_shared_tx(&mut tx, owner).await?;
        let rows = sqlx::query_as::<_, CoverageRow>(EMBEDDING_COVERAGE_SQL)
            .bind(owner.into_inner())
            .bind(non_embeddable_schemas)
            .bind(&models)
            .bind(&dims)
            .bind(host_index)
            .fetch_all(tx.as_mut())
            .await
            .map_err(map_err)?;
        let floor = rows.first().ok_or_else(|| {
            StorageError::Internal("embedding coverage read no minimum route revision row".into())
        })?;
        if !floor.read_committed {
            return Err(StorageError::Internal(
                "embedding route revision floors are read only under READ COMMITTED".into(),
            ));
        }
        let floor = floor
            .min_revision
            .map(|value| int_to_u64(value, "min_revision"))
            .transpose()?;
        super::route_revision::refuse_below_floor(owner, route_revision, floor)?;
        Ok(rows)
    }
    .await;
    let rows = crate::owner_scope::finish_transaction(tx, result).await?;
    rows.into_iter()
        .filter_map(|row| match (row.model_id, row.dim) {
            (Some(model_id), Some(dim)) => Some((model_id, dim, row.counts)),
            _ => None,
        })
        .map(|(model_id, dim, counts)| {
            Ok((
                crate::pgvector::stored_space(model_id, dim)?,
                counts.parse()?,
            ))
        })
        .collect()
}

/// One statement per call, so a purge and a concurrent write see one
/// snapshot. Each table is cut to `$5` rows; a call that deletes that many
/// from a table tells its caller more may be left. `$4` narrows the purge to one series' versions
/// (a transfer); `NULL` is every memory of the Owner. `$6..$8` pin the exact
/// `embedding_heads` keys already locked with `lock_embedding_keys_batch` so
/// the `AFTER DELETE` trigger on `embedding_heads` cannot deadlock with a
/// concurrent remote publication deleting `vector_index_debt` before upserting
/// `embedding_heads`. The `vectors` and `heads` deletes are sibling CTEs, so
/// `PostgreSQL` fixes no order between them; no other transaction deletes the
/// Owner's heads or vectors beside a batch, since each takes the Owner's route
/// revision lock shared, or its owner fence exclusively, first. Jobs go in
/// [`PURGE_EMBEDDING_JOBS_SQL`].
const PURGE_EMBEDDING_SPACES_SQL: &str = "
WITH keep AS (
     SELECT k.model_id, k.dim
       FROM unnest($2::text[], $3::smallint[]) AS k(model_id, dim)
 ),
 doomed_heads AS (
     SELECT entity_id, model_id, dim
       FROM unnest($6::uuid[], $7::text[], $8::smallint[]) AS d(entity_id, model_id, dim)
 ),
 doomed_vectors AS (
     SELECT e.entity_id, e.model_id, e.dim, e.embedding_version, e.chunk_ordinal
       FROM proxiima_core.embeddings e
      WHERE e.owner_id = $1
        AND ($4::uuid[] IS NULL OR e.entity_id = ANY($4::uuid[]))
        AND NOT EXISTS (
            SELECT 1 FROM keep k WHERE k.model_id = e.model_id AND k.dim = e.dim
        )
        AND (
            EXISTS (
                SELECT 1 FROM doomed_heads dh
                 WHERE dh.entity_id = e.entity_id
                   AND dh.model_id = e.model_id
                   AND dh.dim = e.dim
            )
            OR NOT EXISTS (
                SELECT 1 FROM proxiima_core.embedding_heads h
                 WHERE h.entity_id = e.entity_id
                   AND h.model_id = e.model_id
                   AND h.dim = e.dim
            )
        )
      LIMIT $5
 ),
 vectors AS (
     DELETE FROM proxiima_core.embeddings e
      USING doomed_vectors d
      WHERE e.entity_id = d.entity_id
        AND e.model_id = d.model_id
        AND e.dim = d.dim
        AND e.embedding_version = d.embedding_version
        AND e.chunk_ordinal = d.chunk_ordinal
     RETURNING 1
 ),
 heads AS (
     DELETE FROM proxiima_core.embedding_heads h
      USING doomed_heads d
      WHERE h.owner_id = $1
        AND h.entity_id = d.entity_id
        AND h.model_id = d.model_id
        AND h.dim = d.dim
     RETURNING 1
 )
 SELECT (SELECT count(*) FROM vectors)::bigint AS vectors,
        (SELECT count(*) FROM heads)::bigint AS heads";

/// Up to `$5` of `owner`'s jobs outside the spaces `$2, $3` keep, narrowed to
/// one series by `$4` ([`JobsPurged`]), deleted under blocking row locks taken
/// in canonical `(entity_id, model_id, dim)` order, the order a publication
/// settles its claims in. A job another transaction holds is waited for, and
/// its status is rechecked once that transaction commits: a requeue from
/// `failed` to `pending` still goes, and a claim stays. A caller holds no
/// embedding-key lock and no head or vector row while this waits, since a
/// publisher settling its claim locks the row before it waits on its key lock,
/// and a forget deletes a memory's jobs before its heads and vectors.
const PURGE_EMBEDDING_JOBS_SQL: &str = "
WITH doomed_jobs AS (
     SELECT j.job_id
       FROM proxiima_core.embedding_jobs j
      WHERE j.owner_id = $1
        AND ($4::uuid[] IS NULL OR j.entity_id = ANY($4::uuid[]))
        AND j.status <> 'processing'
        AND NOT EXISTS (
            SELECT 1
              FROM unnest($2::text[], $3::smallint[]) AS k(model_id, dim)
             WHERE k.model_id = j.model_id AND k.dim = j.dim
        )
      ORDER BY j.entity_id, j.model_id COLLATE \"C\", j.dim, j.job_id
      FOR UPDATE OF j
      LIMIT $5
 ),
 jobs AS (
     DELETE FROM proxiima_core.embedding_jobs j
      USING doomed_jobs d
      WHERE j.job_id = d.job_id
     RETURNING 1
 )
 SELECT count(*)::bigint FROM jobs";

/// Delete up to `limit` rows per table of `owner`'s embedding state in
/// spaces outside `keep`, the spaces of a route read at `route_revision`, in
/// one transaction: the batch commits whole or deletes nothing.
///
/// The transaction first takes `owner`'s route revision lock exclusively
/// and its owner fence shared, then checks and raises the Owner's minimum
/// revision ([`super::route_revision::admit_purge_tx`]), so a revision below
/// the minimum deletes nothing and no write admitted under an older
/// revision is still open while rows go. It deletes jobs before it takes the
/// embedding-key locks of the heads it deletes with their vectors, the order
/// a forget deletes in. After both it records as retired every space outside
/// `keep` the Owner still has a job or a head in, whatever `limit`, so a
/// `processing` claim the batch keeps and a head a later batch deletes are in
/// a retired space, no space of `keep` stays retired, and the last batch
/// leaves none retired. A batch that deletes vectors or heads counts up the
/// Owner's purge epoch in the same transaction, so no vector search cursor
/// minted before it resumes.
///
/// # Errors
///
/// `ConstraintViolation` for a negative limit; `RouteRevisionStale` when the
/// minimum does not admit `route_revision`; otherwise maps SQL failures
/// through the shared mapper.
/// `Proxiima.Embeddings.purgeJob`.
pub(crate) async fn purge_embedding_spaces(
    pool: &sqlx::PgPool,
    platform: &crate::PgPlatformScope,
    owner: &OwnerId,
    keep: &[EmbeddingSpace],
    limit: i64,
    route_revision: Option<u64>,
) -> Result<EmbeddingPurgeOutcome, StorageError> {
    let limit = ensure_nonnegative_limit(limit)?;
    // Route revision lock (exclusive) -> shared owner fence -> job rows ->
    // canonical embedding keys -> head and vector deletes + vector_index_debt
    // trigger -> the Owner's route row (retired spaces, purge epoch). The
    // exclusive lock keeps out every writer, reconcile, publisher, forget,
    // source-scoped erase and schema evolution of the Owner, all of which
    // take it shared (an evolution without waiting) before they touch its
    // embedding rows, and every other writer of the route row, so none of
    // them is between its deletes while a batch runs and the order of the
    // batch's sibling deletes below meets no other deleter. A
    // whole-owner erase takes the owner fence exclusively instead, which the
    // batch waits for before any row. Jobs before keys means the purge holds
    // no key, head or vector while it waits on a job row a publisher settling
    // its claim holds.
    let mut tx = crate::platform_scope::begin_platform_transaction(pool, platform).await?;
    let result = async {
        super::route_revision::admit_purge_tx(&mut tx, owner, route_revision).await?;
        let jobs =
            purge_jobs_in_tx(&mut tx, owner.into_inner(), keep, JobsPurged::Owner, limit).await?;
        let (vectors, heads) =
            purge_vectors_and_heads_in_tx(&mut tx, owner.into_inner(), keep, None, limit).await?;
        super::route_revision::retire_spaces_tx(tx.as_mut(), owner, keep).await?;
        if vectors > 0 || heads > 0 {
            super::route_revision::advance_purge_epoch_tx(tx.as_mut(), owner).await?;
        }
        Ok(EmbeddingPurgeOutcome {
            vectors,
            heads,
            jobs,
        })
    }
    .await;
    crate::owner_scope::finish_transaction(tx, result).await
}

/// A destination with no route keeps none of the series' embedding state
/// ([`JobsPurged::Series`]). The move of the jobs already locked their rows,
/// so this waits for none of them.
const DROP_SERIES_EMBEDDINGS_SQL: &str = "
WITH vectors AS (
     DELETE FROM proxiima_core.embeddings
      WHERE owner_id = $1 AND entity_id = ANY($2::uuid[])
     RETURNING 1
 ),
 heads AS (
     DELETE FROM proxiima_core.embedding_heads
      WHERE owner_id = $1 AND entity_id = ANY($2::uuid[])
     RETURNING 1
 ),
 jobs AS (
     DELETE FROM proxiima_core.embedding_jobs
      WHERE owner_id = $1 AND entity_id = ANY($2::uuid[])
     RETURNING 1
 )
 SELECT (SELECT count(*) FROM vectors)::bigint AS vectors,
        (SELECT count(*) FROM heads)::bigint AS heads,
        (SELECT count(*) FROM jobs)::bigint AS jobs";

/// After the versions in `ts` move to `owner_id`, drop their vectors, heads
/// and jobs in spaces the destination's route does not name
/// ([`JobsPurged::Series`]).
pub(crate) async fn purge_series_embedding_spaces_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: uuid::Uuid,
    keep: &[EmbeddingSpace],
    ts: &[uuid::Uuid],
) -> Result<EmbeddingPurgeOutcome, StorageError> {
    if !keep.is_empty() {
        let (vectors, heads) =
            purge_vectors_and_heads_in_tx(tx, owner_id, keep, Some(ts), i64::MAX).await?;
        let jobs = purge_jobs_in_tx(tx, owner_id, keep, JobsPurged::Series(ts), i64::MAX).await?;
        return Ok(EmbeddingPurgeOutcome {
            vectors,
            heads,
            jobs,
        });
    }
    let head_keys: Vec<(uuid::Uuid, String, i16)> = sqlx::query_as(
        "SELECT h.entity_id, h.model_id, h.dim
           FROM proxiima_core.embedding_heads h
          WHERE h.owner_id = $1
            AND h.entity_id = ANY($2::uuid[])
          ORDER BY h.entity_id, h.model_id, h.dim",
    )
    .bind(owner_id)
    .bind(ts)
    .fetch_all(tx.as_mut())
    .await
    .map_err(map_err)?;
    super::lock_embedding_keys_batch(tx.as_mut(), &head_keys).await?;
    let (vectors, heads, jobs): (i64, i64, i64) = sqlx::query_as(DROP_SERIES_EMBEDDINGS_SQL)
        .bind(owner_id)
        .bind(ts)
        .fetch_one(tx.as_mut())
        .await
        .map_err(map_err)?;
    Ok(EmbeddingPurgeOutcome {
        vectors: int_to_u64(vectors, "purged vector")?,
        heads: int_to_u64(heads, "purged head")?,
        jobs: int_to_u64(jobs, "purged job")?,
    })
}

/// Up to `limit` vectors and heads outside `keep`, under the canonical
/// embedding-key locks of the heads it deletes; returns their counts.
async fn purge_vectors_and_heads_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: uuid::Uuid,
    keep: &[EmbeddingSpace],
    ts: Option<&[uuid::Uuid]>,
    limit: i64,
) -> Result<(u64, u64), StorageError> {
    let (models, dims) = space_columns(keep);
    let head_keys: Vec<(uuid::Uuid, String, i16)> = sqlx::query_as(
        "SELECT h.entity_id, h.model_id, h.dim
           FROM proxiima_core.embedding_heads h
          WHERE h.owner_id = $1
            AND ($4::uuid[] IS NULL OR h.entity_id = ANY($4::uuid[]))
            AND NOT EXISTS (
                SELECT 1
                  FROM unnest($2::text[], $3::smallint[]) AS k(model_id, dim)
                 WHERE k.model_id = h.model_id AND k.dim = h.dim
            )
          ORDER BY h.entity_id, h.model_id, h.dim
          LIMIT $5",
    )
    .bind(owner_id)
    .bind(&models)
    .bind(&dims)
    .bind(ts)
    .bind(limit)
    .fetch_all(tx.as_mut())
    .await
    .map_err(map_err)?;
    super::lock_embedding_keys_batch(tx.as_mut(), &head_keys).await?;
    let mut head_entities = Vec::with_capacity(head_keys.len());
    let mut head_models = Vec::with_capacity(head_keys.len());
    let mut head_dims = Vec::with_capacity(head_keys.len());
    for (entity_id, model_id, dim) in &head_keys {
        head_entities.push(*entity_id);
        head_models.push(model_id.as_str());
        head_dims.push(*dim);
    }
    let (vectors, heads): (i64, i64) = sqlx::query_as(PURGE_EMBEDDING_SPACES_SQL)
        .bind(owner_id)
        .bind(&models)
        .bind(&dims)
        .bind(ts)
        .bind(limit)
        .bind(&head_entities)
        .bind(&head_models)
        .bind(&head_dims)
        .fetch_one(tx.as_mut())
        .await
        .map_err(map_err)?;
    Ok((
        int_to_u64(vectors, "purged vector")?,
        int_to_u64(heads, "purged head")?,
    ))
}

/// Up to `limit` jobs outside `keep`, as [`PURGE_EMBEDDING_JOBS_SQL`] locks
/// them; returns their count.
/// Which of an Owner's jobs outside a route a purge deletes.
#[derive(Debug, Clone, Copy)]
enum JobsPurged<'a> {
    /// Every series of the Owner, a `processing` claim kept: the purge
    /// records the claim's space as retired, so a schema evolution queues no
    /// successor there, and a later batch deletes the claim once it settled.
    Owner,
    /// All jobs of the transferred versions outside the destination's route:
    /// the move already ended their claims (`Proxiima.Embeddings.transferJob`).
    /// A transfer records no retired spaces, so it leaves no unrouted job
    /// from which a schema evolution could queue a successor.
    Series(&'a [uuid::Uuid]),
}

async fn purge_jobs_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: uuid::Uuid,
    keep: &[EmbeddingSpace],
    purged: JobsPurged<'_>,
    limit: i64,
) -> Result<u64, StorageError> {
    let (models, dims) = space_columns(keep);
    let ts = match purged {
        JobsPurged::Owner => None,
        JobsPurged::Series(ts) => Some(ts),
    };
    let jobs: i64 = sqlx::query_scalar(PURGE_EMBEDDING_JOBS_SQL)
        .bind(owner_id)
        .bind(&models)
        .bind(&dims)
        .bind(ts)
        .bind(limit)
        .fetch_one(tx.as_mut())
        .await
        .map_err(map_err)?;
    int_to_u64(jobs, "purged job")
}

/// Queue the hot head of every series of `handles` for every route space it
/// has no vector in: a transfer's other leg, so the moved memories are
/// embedded under the destination's route. A head under a non-embeddable
/// schema, or one whose row is forgotten, queues nothing.
pub(crate) async fn enqueue_series_heads_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: uuid::Uuid,
    handles: &[uuid::Uuid],
    route: RouteSpaces<'_>,
) -> Result<(), StorageError> {
    if route.spaces.is_empty() {
        return Ok(());
    }
    let (models, dims) = space_columns(route.spaces.spaces());
    sqlx::query(
        "INSERT INTO proxiima_core.embedding_jobs (entity_id, model_id, dim, owner_id)
         SELECT mh.t, r.model_id, r.dim, $2
           FROM proxiima_core.memory_head mh
           JOIN proxiima_core.live_memory m ON m.handle = mh.handle AND m.t = mh.t
          CROSS JOIN unnest($3::text[], $4::smallint[]) AS r(model_id, dim)
          WHERE mh.handle = ANY($1::uuid[])
            AND mh.schema_id <> ALL($5::text[])
            AND NOT EXISTS (
                SELECT 1
                  FROM proxiima_core.embedding_heads h
                 WHERE h.entity_id = mh.t
                   AND h.model_id = r.model_id
                   AND h.dim = r.dim
            )
         ON CONFLICT (owner_id, entity_id, model_id, dim) DO NOTHING",
    )
    .bind(handles)
    .bind(owner_id)
    .bind(&models)
    .bind(&dims)
    .bind(route.non_embeddable_schemas)
    .execute(tx.as_mut())
    .await
    .map_err(map_err)?;
    Ok(())
}

pub(super) fn space_columns(spaces: &[EmbeddingSpace]) -> (Vec<String>, Vec<i16>) {
    spaces
        .iter()
        .map(|space| {
            (
                space.model_id().to_owned(),
                crate::pgvector::Lane::of(space.dim()).width,
            )
        })
        .unzip()
}
