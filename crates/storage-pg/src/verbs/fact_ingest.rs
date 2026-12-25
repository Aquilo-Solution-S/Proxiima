//! `FactIngest` verb — atomic insert of a Fact `memory` + optional
//! `blob_id` citation.
//!
//! Every write helper here is `pub(crate)`: they are the body of the
//! `FactIngestPort` / `WriteSession` implementations in `crate::ports`, not
//! an API. A caller reaches a Fact write through `Engine`/`UnitOfWork`,
//! which is the one path that maintains the search-projection row, the
//! sketch, and the embedding enqueue together with the Fact. A second
//! entry point that skipped any of those would make them optional.
//!
//! This module has no spiice-facing items. Spiices implement
//! `PgMemorySidecar` (normally via `pg_sidecar!`), reached through
//! `proxiima::spiice`; they cannot invoke it — see
//! [`crate::sidecars::SidecarInsertPermit`].

use crate::access::upload_completion::UploadStatus;
use std::future::Future;
use std::pin::Pin;

use proxiima_core::verbs::fact_ingest::{
    AuthorizedCitation, AuthorizedNodeLinks, FactIngestOutcome, FactWriteCommand,
};
use proxiima_core::verbs::schema::PayloadKind;
use proxiima_core::{AuthorizedFactWrite, MemoryId, OwnerId, SidecarPayload, StorageError};
use sqlx::{Acquire, PgPool, Postgres, Transaction};

pub(crate) use super::memory_timeseries::ContentResolution;
use super::memory_timeseries::HeldOwnerFences;
use crate::access::scope_surfaces::ScopeFenceTarget;
use crate::error::{map_err, with_bounded_retry};
use crate::sidecars::PgSidecarRegistryFrozen;

pub type FactIngestSidecarFuture<'t> =
    Pin<Box<dyn Future<Output = Result<(), StorageError>> + Send + 't>>;

/// What the Fact admissions of one transaction already hold, so a later Fact
/// of the same transaction takes none of it again: the owner and source
/// fences and `owners` rows its new admissions committed, and the latest
/// route each Owner's writes were admitted and persisted under.
///
/// Every entry is held until the transaction ends: an admission records its
/// fences only once its savepoint was released into the transaction, and a
/// route only once its admission was persisted. A route entry stands for the
/// route revision lock and the floor-write lock the admission holds, and for
/// the floor raise, retired-space drop and catch-up it already wrote, so an
/// identical route admits nothing new. Only the latest route of an Owner is
/// kept, and it is dropped before any other route of that Owner is admitted,
/// so a route an Owner's minimum has since passed is admitted again and
/// refused.
#[derive(Debug, Default)]
pub(crate) struct SessionWriteCache {
    fences: HeldOwnerFences,
    routes: std::collections::BTreeMap<OwnerId, proxiima_core::WriteSpaces>,
    /// Looked up before the transaction commits
    /// ([`TouchedConversations::prove`](super::decision_proof::TouchedConversations::prove)).
    pub(crate) conversations: super::decision_proof::TouchedConversations,
}

impl SessionWriteCache {
    /// Whether `owner`'s latest admitted route is exactly `spaces`.
    pub(crate) fn route_admitted(
        &self,
        owner: &OwnerId,
        spaces: &proxiima_core::WriteSpaces,
    ) -> bool {
        self.routes.get(owner) == Some(spaces)
    }

    /// The admitted route whose revision is `owner`'s minimum: admission
    /// raised the minimum to it, and its floor-write lock keeps every other
    /// raise out until the transaction ends. An unrouted write settles none.
    pub(crate) fn settling_route(&self, owner: &OwnerId) -> Option<&proxiima_core::WriteSpaces> {
        self.routes
            .get(owner)
            .filter(|spaces| !spaces.is_unrouted())
    }

    /// Drop `owner`'s route, before anything else admits a route of it.
    pub(crate) fn forget_route(&mut self, owner: &OwnerId) {
        self.routes.remove(owner);
    }

    /// Drop every route, after a write that settles route rows of its own.
    pub(crate) fn forget_routes(&mut self) {
        self.routes.clear();
    }
}

/// How [`ingest_core`] settles the write's side effects: which embedding
/// spaces to enqueue and how the write's citation resolves to a `blob_id`.
#[derive(Debug, Clone, Copy)]
struct IngestCoreOptions<'a> {
    embedding_spaces: &'a proxiima_core::WriteSpaces,
    citation: &'a AuthorizedCitation,
}

/// What this Fact admission declares about its own rows: the sidecar tables
/// it actually inserts and the lifecycle scopes its payloads belong to. One
/// value, because both are read off the same payload set and a route that
/// carried the tables without the scopes would admit a row a concurrent
/// scope erase cannot see.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FactAdmissionInput<'a> {
    pub(crate) store_number: u16,
    pub(crate) natural_key: Option<&'a super::memory_timeseries::MemoryNaturalKey>,
    pub(crate) sidecar_tables: &'a [String],
    /// The declared scopes to fence, already sorted and deduplicated. Empty
    /// for a payload-less write; a write whose payload declares a scope and
    /// whose caller passes `&[]` here would admit a row a concurrent scope
    /// erase cannot see, which is the defect this field exists to make
    /// unspellable at the call site.
    pub(crate) scopes: &'a [ScopeFenceTarget],
    /// The `CloudEvents` record this admission captures — draft AND the
    /// limits it is sealed under — when its schema is registered
    /// listenable. `None` is the overwhelmingly common case and costs the
    /// write path nothing.
    ///
    /// Borrowed straight off the authorization witness. This backend adds
    /// nothing to it and, in particular, holds no limits of its own: the
    /// engine's [`PublicationConfig`] is the single authority.
    ///
    /// [`PublicationConfig`]: proxiima_core::publication::PublicationConfig
    pub(crate) publication: Option<&'a proxiima_core::publication::PublicationPlan>,
    pub(crate) uuid_generator: &'a proxiima_core::MemoryUuidGenerator,
}

pub(crate) fn fact_natural_key(
    draft: &FactWriteCommand,
    sidecar_table: Option<&str>,
    columns: &[String],
    authorized_values: Option<&proxiima_core::NaturalKeySnapshot>,
    reobserve_displaced: bool,
    payloads: &[SidecarPayload],
    registry: &PgSidecarRegistryFrozen,
) -> Result<Option<super::memory_timeseries::MemoryNaturalKey>, StorageError> {
    if draft.handle.is_some() || columns.is_empty() {
        return Ok(None);
    }
    let table = sidecar_table.ok_or_else(|| {
        StorageError::ConstraintViolation(
            "natural-key columns require a declared sidecar table".into(),
        )
    })?;
    let key_column = registry.memory_key_column(table).ok_or_else(|| {
        StorageError::ConstraintViolation(format!(
            "natural-key sidecar table {table} is not registered"
        ))
    })?;
    let mut matches = payloads.iter().filter(|payload| {
        payload.kind == PayloadKind::Fact
            && payload.schema_id == draft.schema_id
            && payload.schema_version == draft.schema_version
    });
    let payload = matches.next().ok_or_else(|| {
        StorageError::ConstraintViolation(
            "natural-key selection requires the typed Fact payload supplied during authorization"
                .into(),
        )
    })?;
    if matches.next().is_some() {
        return Err(StorageError::ConstraintViolation(
            "natural-key selection requires exactly one matching typed Fact payload".into(),
        ));
    }
    let values = payload.natural_key();
    if let Some(expected) = authorized_values {
        if Some(expected) != values.as_ref() {
            return Err(StorageError::ConstraintViolation(
                "natural-key binding differs from the authorized Fact sidecar".into(),
            ));
        }
    } else {
        return Err(StorageError::ConstraintViolation(
            "natural-key binding is missing; supply the typed Fact payload during authorization"
                .into(),
        ));
    }
    let snapshot = values.ok_or_else(|| {
        StorageError::ConstraintViolation("typed Fact payload has no natural-key projection".into())
    })?;
    Ok(Some(super::memory_timeseries::MemoryNaturalKey {
        sidecar_table: table.to_owned(),
        memory_key_column: key_column.to_owned(),
        snapshot,
        reobserve_displaced,
    }))
}

/// Authorization-bearing inputs shared by every Fact persistence route.
#[derive(Debug, Clone)]
struct AuthorizedFactInput<'a> {
    owner: &'a OwnerId,
    writer: proxiima_core::WriterAttribution,
    draft: &'a FactWriteCommand,
    payloads: &'a [SidecarPayload],
    links: &'a AuthorizedNodeLinks,
    reads: &'a proxiima_core::BoundReadSet,
    /// The version that must still be the head of the draft's series.
    required_head: Option<MemoryId>,
    /// Conversation id when the typed payload is `UtteranceV1`.
    utterance_conversation_id: Option<&'a str>,
    /// Conversation ids named by new sentences of `DecisionV1`, for the
    /// erased-conversation id floor.
    decision_conversation_ids: Vec<&'a str>,
}

impl<'a> AuthorizedFactInput<'a> {
    fn new(authorized: &'a AuthorizedFactWrite) -> Result<Self, StorageError> {
        let permit = authorized.owner_write_permit();
        let scope = crate::owner_scope::require_owner_scope(permit.owner_scope())?;
        let utterance_conversation_id = authorized
            .sidecar_payloads()
            .iter()
            .find_map(|payload| payload.downcast_ref::<proxiima_core::UtteranceV1>())
            .map(|utterance| utterance.conversation_id.as_str());
        let mut decision_conversation_ids: Vec<&'a str> = authorized
            .sidecar_payloads()
            .iter()
            .filter_map(|payload| payload.downcast_ref::<proxiima_core::DecisionV1>())
            .flat_map(|decision| decision.basis.new.iter())
            .filter_map(|sentence| sentence.conversation_id.as_deref())
            .collect();
        decision_conversation_ids.sort_unstable();
        decision_conversation_ids.dedup();
        Ok(Self {
            owner: permit.owner(),
            writer: scope.writer(),
            draft: authorized.draft(),
            payloads: authorized.sidecar_payloads(),
            links: authorized.links(),
            reads: permit.reads(),
            required_head: authorized.required_head(),
            utterance_conversation_id,
            decision_conversation_ids,
        })
    }
}

/// Pool-scoped `FactIngest`. Opens its own transaction; commits on
/// success.
///
/// # Errors
///
/// Constraint violations map to `ConstraintViolation`; sqlx failures
/// map to `Internal`.
pub(crate) async fn ingest_authorized_fact_atomic(
    pool: &PgPool,
    authorized: &AuthorizedFactWrite,
    embedding_spaces: &proxiima_core::WriteSpaces,
    store_number: u16,
) -> Result<FactIngestOutcome, StorageError> {
    // Retry the whole transaction on transient deadlock/serialization.
    with_bounded_retry(move || async move {
        let mut tx = crate::platform_scope::begin_owner_write_transaction(
            pool,
            authorized.owner_write_permit(),
        )
        .await?;
        let outcome =
            ingest_fact_command_in_tx(&mut tx, authorized, embedding_spaces, store_number).await?;
        tx.commit().await?;
        Ok(outcome)
    })
    .await
}

/// Run the `FactIngest` body inside an already-open transaction. The
/// caller owns `tx` and is responsible for committing or rolling back.
///
/// Crate-private transaction body for the authorized Fact write. External
/// spiices bundle sidecars via the `FactIngestContext`-based helpers.
///
/// # Errors
///
/// Constraint violations map to `ConstraintViolation`; sqlx failures
/// map to `Internal`.
pub(crate) async fn ingest_fact_command_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    authorized: &AuthorizedFactWrite,
    embedding_spaces: &proxiima_core::WriteSpaces,
    store_number: u16,
) -> Result<FactIngestOutcome, StorageError> {
    // Sidecars, citations and publication require typed Fact persistence.
    if !authorized.sidecar_payloads().is_empty() {
        return Err(StorageError::ConstraintViolation(
            "typed Fact sidecars require the typed persistence path".into(),
        ));
    }
    match authorized.citation() {
        AuthorizedCitation::None => {}
        AuthorizedCitation::Inline { .. } | AuthorizedCitation::Reference(_) => {
            return Err(StorageError::ConstraintViolation(
                "a cited Fact requires the typed persistence path".into(),
            ));
        }
    }
    // The receipt-only route carries no typed payload, so there is nothing
    // to export. Core refuses a listenable schema here before it mints the
    // witness; this is the storage backstop for a caller that reached the
    // port directly.
    if authorized.publication().is_some() {
        return Err(StorageError::from(
            proxiima_core::publication::PublicationError::UntypedListenableWrite {
                schema_id: authorized.draft().schema_id.as_str().to_owned(),
            },
        ));
    }
    // The route revision lock comes before every other lock of the owner.
    let route = crate::verbs::fact_embeddings::admit_route_revision_tx(
        tx,
        authorized.owner_write_permit().owner(),
        embedding_spaces,
    )
    .await?;
    let options = IngestCoreOptions {
        embedding_spaces,
        citation: authorized.citation(),
    };
    let outcome = ingest_core(
        tx,
        &mut HeldOwnerFences::default(),
        AuthorizedFactInput::new(authorized)?,
        options,
        FactAdmissionInput {
            store_number,
            natural_key: None,
            sidecar_tables: &[],
            // The untyped Fact write: this route carries no `SidecarPayload`
            // at all (`FactIngestPort::ingest_authorized_fact_atomic` refuses
            // one that declares references), so there is no payload to read a
            // scope off and no sidecar row for a scope erase to sweep.
            scopes: &[],
            publication: None,
            uuid_generator: &super::memory_timeseries::PROCESS_GLOBAL_UUID_GENERATOR,
        },
        ContentResolution {
            content_id: None,
            payloads: None,
        },
        |_tx, _outcome| Box::pin(async { Ok(()) }),
    )
    .await?;
    route.persist(tx).await?;
    Ok(outcome)
}

fn reject_unstamped_memory_tables(
    sidecars: &PgSidecarRegistryFrozen,
    tables: &[String],
) -> Result<(), StorageError> {
    for table in tables {
        if !sidecars.is_memory_sidecar_table(table) {
            return Err(StorageError::ConstraintViolation(format!(
                "stamped sidecar table {table} is not registered"
            )));
        }
    }
    Ok(())
}

async fn persist_citation_timeseries(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    draft: &FactWriteCommand,
    citation: &AuthorizedCitation,
) -> Result<Option<uuid::Uuid>, StorageError> {
    match citation {
        AuthorizedCitation::None => persist_draft_citation(tx, owner, draft).await,
        AuthorizedCitation::Inline { object, .. } => upsert_blob(
            tx,
            owner,
            object.schema_id().as_str(),
            object.content_hash(),
        )
        .await
        .map(Some),
        AuthorizedCitation::Reference(cited_object_id) => {
            verify_cited_object_ref_in_tx(tx, owner, *cited_object_id).await?;
            Ok(Some(*cited_object_id))
        }
    }
}

// `Proxiima.Identity.schemaAuthority` and `Proxiima.Citations.inlineKey`.
async fn upsert_blob(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    schema_id: &str,
    content_hash: &[u8; 32],
) -> Result<uuid::Uuid, StorageError> {
    let owner_id = crate::access::owner_registry::ensure_owner_row(tx.as_mut(), owner).await?;
    if schema_id == proxiima_core::UPLOADED_BLOB_SCHEMA_ID {
        require_staged_upload(tx, owner_id, content_hash).await?;
    }
    sqlx::query_scalar(
        "INSERT INTO proxiima_core.blob (owner_id, schema_id, content_hash)
         VALUES ($1, $2, $3)
         ON CONFLICT (owner_id, schema_id, content_hash)
         DO UPDATE SET schema_id = EXCLUDED.schema_id
         RETURNING blob_id",
    )
    .bind(owner_id)
    .bind(schema_id)
    .bind(&content_hash[..])
    .fetch_one(tx.as_mut())
    .await
    .map_err(map_err)
}

/// Prefer live rows and hold the share lock until the Fact commits so abort
/// or expiry cannot invalidate it.
async fn require_staged_upload(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: uuid::Uuid,
    content_hash: &[u8; 32],
) -> Result<(), StorageError> {
    let status: Option<UploadStatus> = sqlx::query_scalar(
        "SELECT status FROM proxiima_core.blob_uploads
          WHERE owner_id = $1 AND content_hash = $2
          ORDER BY status IN ('pending', 'completed') DESC
          LIMIT 1
            FOR SHARE",
    )
    .bind(owner_id)
    .bind(&content_hash[..])
    .fetch_optional(tx.as_mut())
    .await
    .map_err(map_err)?;
    check_staged_upload(status)
}

// `Proxiima.Citations.uploadSupportsCitation`.
fn check_staged_upload(status: Option<UploadStatus>) -> Result<(), StorageError> {
    match status {
        Some(UploadStatus::Pending | UploadStatus::Completed) => Ok(()),
        Some(UploadStatus::Aborted) => Err(StorageError::Conflict(
            "upload is aborted; prepare and stage the bytes again".into(),
        )),
        Some(UploadStatus::Expired) => Err(StorageError::Conflict(
            "upload is expired; prepare and stage the bytes again".into(),
        )),
        None => Err(StorageError::ConstraintViolation(
            "uploaded-blob citation has no staged or completed upload of that content for this owner"
                .into(),
        )),
    }
}

async fn persist_draft_citation(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    draft: &FactWriteCommand,
) -> Result<Option<uuid::Uuid>, StorageError> {
    let Some(citation) = &draft.citation else {
        return Ok(None);
    };
    upsert_blob(
        tx,
        owner,
        citation.object.schema_id.as_str(),
        &citation.object.content_hash,
    )
    .await
    .map(Some)
}

async fn citation_object_for_t(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: uuid::Uuid,
    memory_id: MemoryId,
) -> Result<Option<uuid::Uuid>, StorageError> {
    // A replay may answer a forgotten Fact; its citation is still its own.
    let lifecycle = crate::lifecycle_scope::PgLifecycleScope::enter(tx.as_mut()).await?;
    let blob_id: Result<Option<Option<uuid::Uuid>>, StorageError> = sqlx::query_scalar(
        "SELECT blob_id FROM proxiima_core.memory_including_forgotten WHERE t = $1 AND owner_id = $2",
    )
    .bind(memory_id.into_inner())
    .bind(owner_id)
    .fetch_optional(tx.as_mut())
    .await
    .map_err(map_err);
    Ok(lifecycle.finish(tx.as_mut(), blob_id).await?.flatten())
}

/// Verify a by-ref citation target: the cited object must exist for the
/// Fact's owner. The failure is a caller-fixable `ConstraintViolation`
/// whose message the MCP surface passes through verbatim.
async fn verify_cited_object_ref_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    cited_object_id: uuid::Uuid,
) -> Result<(), StorageError> {
    let owner_id = owner.into_inner();
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1
               FROM proxiima_core.blob
              WHERE blob_id = $1
                AND owner_id = $2
         )",
    )
    .bind(cited_object_id)
    .bind(owner_id)
    .fetch_one(tx.as_mut())
    .await
    .map_err(map_err)?;

    // `Proxiima.Citations.referenceAdmitted` and `Causa.citation_owner_match`.
    // Foreign and missing objects get the same refusal.
    if !exists {
        return Err(StorageError::ConstraintViolation(format!(
            "cited object {cited_object_id} not found for this owner"
        )));
    }
    Ok(())
}

/// Run gated `FactIngest` with its typed sidecars and the citation its
/// authorization settled inside an already-open transaction. The witness
/// proves the draft passed core authorization, owner stamping, and schema
/// validation before storage saw it.
///
/// A Fact without a cited object resolves its owner-scoped `Content` from
/// its payloads. A cited Fact resolves none, and every table it stamps must
/// be a registered memory sidecar. An inline citation that names an upload
/// fences the owner and the upload's object key before admission, and
/// completes the upload row after it.
///
/// # Errors
///
/// `ConstraintViolation` when a cited Fact stamps an unregistered table or
/// a referenced cited object is missing for the Fact's owner; otherwise
/// storage errors from Fact materialization, citation, upload completion or
/// sidecar insertion. The caller owns transaction rollback/commit.
pub(crate) async fn ingest_authorized_fact_in_tx<F>(
    tx: &mut Transaction<'_, Postgres>,
    cache: &mut SessionWriteCache,
    sidecars: &PgSidecarRegistryFrozen,
    authorized: &AuthorizedFactWrite,
    embedding_spaces: &proxiima_core::WriteSpaces,
    input: FactAdmissionInput<'_>,
    sidecar: F,
) -> Result<FactIngestOutcome, StorageError>
where
    F: for<'t> FnOnce(
        &'t mut Transaction<'_, Postgres>,
        &'t FactIngestOutcome,
    ) -> FactIngestSidecarFuture<'t>,
{
    let owner = authorized.owner_write_permit().owner();
    // The route revision lock comes before every other lock of the owner. An
    // identical route an earlier write of this transaction admitted and
    // persisted holds it, and its floor-write lock, until commit.
    let route = if cache.route_admitted(owner, embedding_spaces) {
        None
    } else {
        cache.forget_route(owner);
        Some(
            crate::verbs::fact_embeddings::admit_route_revision_tx(tx, owner, embedding_spaces)
                .await?,
        )
    };
    let (content, upload) = match authorized.citation() {
        AuthorizedCitation::None => (
            ContentResolution {
                content_id: None,
                payloads: Some(authorized.sidecar_payloads()),
            },
            None,
        ),
        AuthorizedCitation::Inline {
            upload_completion, ..
        } => {
            reject_unstamped_memory_tables(sidecars, input.sidecar_tables)?;
            // Admission replays can return before the ordinary owner fence.
            // Fence both new writes and replays before any corpus row locks:
            // the owner, then the upload's own canonical key and any payload
            // it mounts (`Proxiima.Citations.publicationLockOrder`).
            if let Some(settlement) = upload_completion {
                if !cache.fences.holds_owner(owner) {
                    crate::access::fences::lock_owner_fence_shared_tx(tx, owner).await?;
                }
                let keys = crate::access::upload_completion::completion_fence_keys(
                    settlement.upload_id(),
                    settlement.reuse(),
                );
                crate::access::fences::lock_object_keys_tx(tx, &keys).await?;
            }
            (CITED_CONTENT, upload_completion.as_ref())
        }
        AuthorizedCitation::Reference(_) => {
            reject_unstamped_memory_tables(sidecars, input.sidecar_tables)?;
            (CITED_CONTENT, None)
        }
    };
    let options = IngestCoreOptions {
        embedding_spaces,
        citation: authorized.citation(),
    };
    let outcome = ingest_core(
        tx,
        &mut cache.fences,
        AuthorizedFactInput::new(authorized)?,
        options,
        input,
        content,
        sidecar,
    )
    .await?;
    cache.conversations.note(authorized, &outcome);
    // `Proxiima.Citations.uploadPublicationOrder`.
    if let Some(settlement) = upload {
        let cited_object_id = outcome.cited_object_id.ok_or_else(|| {
            StorageError::Internal("upload completion requires a cited object".into())
        })?;
        crate::access::upload_completion::complete_upload_in_tx(
            tx,
            owner,
            settlement.upload_id(),
            cited_object_id,
            settlement.reuse(),
        )
        .await?;
    }
    if let Some(route) = route {
        route.persist(tx).await?;
        if !embedding_spaces.is_declined() {
            cache.routes.insert(*owner, embedding_spaces.clone());
        }
    }
    Ok(outcome)
}

/// A cited Fact resolves no owner-scoped `Content`.
const CITED_CONTENT: ContentResolution<'static> = ContentResolution {
    content_id: None,
    payloads: None,
};

async fn ingest_core<F>(
    tx: &mut Transaction<'_, Postgres>,
    fences: &mut HeldOwnerFences,
    authorized: AuthorizedFactInput<'_>,
    options: IngestCoreOptions<'_>,
    input: FactAdmissionInput<'_>,
    content: ContentResolution<'_>,
    sidecar: F,
) -> Result<FactIngestOutcome, StorageError>
where
    F: for<'t> FnOnce(
        &'t mut Transaction<'_, Postgres>,
        &'t FactIngestOutcome,
    ) -> FactIngestSidecarFuture<'t>,
{
    let mut retried_collision = false;
    let (mut outcome, occurred_at, blob_id) = loop {
        let mut attempt = tx.begin().await.map_err(map_err)?;
        let held = fences.held(authorized.owner, authorized.draft);
        match admit_fact(&mut attempt, &authorized, options, input, content, held).await {
            Ok(outcome) => {
                attempt.commit().await.map_err(map_err)?;
                // Only now are the savepoint's fences the transaction's.
                if !outcome.0.idempotent_replay {
                    fences.record(*authorized.owner, authorized.draft);
                }
                break outcome;
            }
            Err(StorageError::MemoryIdCollision) if !retried_collision => {
                attempt.rollback().await.map_err(map_err)?;
                retried_collision = true;
            }
            Err(StorageError::MemoryIdCollision) => return Err(crate::error::collision_exhausted()),
            Err(
                error @ StorageError::Refused {
                    rule: proxiima_core::StorageRule::UtteranceErased,
                    ..
                },
            ) => {
                attempt.rollback().await.map_err(map_err)?;
                return Err(error);
            }
            Err(error) => return Err(error),
        }
    };
    let owner = authorized.owner;
    // Replay reuses the original `(handle, t)`. The sidecar row is already
    // there; inserting again trips `<table>_pkey` on `t`.
    if !outcome.idempotent_replay {
        sidecar(tx, &outcome).await?;
        // The capture. Same transaction as the `memory` row and the typed
        // sidecars, and guarded by the same `!idempotent_replay` test: a
        // receipt replay reuses `(handle, t)`, so re-capturing would trip
        // the outbox primary key — and, if it somehow did not, would put a
        // second copy of one Fact on the wire.
        if let Some(plan) = input.publication {
            let position =
                crate::verbs::publication_outbox::next_series_position(tx, outcome.handle).await?;
            // `Proxiima.Publication.atomicCapture`.
            crate::verbs::publication_outbox::capture_publication_in_tx(
                tx,
                owner.into_inner(),
                outcome.memory_id.into_inner(),
                occurred_at,
                plan,
                position,
            )
            .await?;
        }
    }
    if outcome.idempotent_replay {
        outcome.cited_object_id =
            citation_object_for_t(tx, owner.into_inner(), outcome.memory_id).await?;
    } else {
        outcome.cited_object_id = blob_id;
        crate::verbs::fact_embeddings::enqueue_embedding_jobs_in_tx(
            tx,
            owner.into_inner(),
            outcome.memory_id.into_inner(),
            options.embedding_spaces.spaces(),
        )
        .await?;
    }
    Ok(outcome)
}

/// Admit all identity-dependent rows before invoking the once-only sidecar.
async fn admit_fact(
    tx: &mut Transaction<'_, Postgres>,
    authorized: &AuthorizedFactInput<'_>,
    options: IngestCoreOptions<'_>,
    input: FactAdmissionInput<'_>,
    content: ContentResolution<'_>,
    held: super::memory_timeseries::FencesHeld,
) -> Result<
    (
        FactIngestOutcome,
        Option<time::OffsetDateTime>,
        Option<uuid::Uuid>,
    ),
    StorageError,
> {
    let AuthorizedFactInput {
        owner,
        writer,
        draft,
        payloads,
        links,
        reads,
        required_head,
        utterance_conversation_id,
        decision_conversation_ids,
    } = authorized;
    let prepared = super::memory_timeseries::prepare_fact_memory_admission(
        tx,
        super::memory_timeseries::MemoryAdmissionDraft {
            store_number: input.store_number,
            natural_key: input.natural_key,
            owner,
            writer: *writer,
            draft,
            origins: links.origins(),
            references: links.references(),
            sidecar_tables: input.sidecar_tables,
            scopes: input.scopes,
            payloads,
            reads,
        },
        *required_head,
        held,
        *utterance_conversation_id,
        decision_conversation_ids,
        input.uuid_generator,
    )
    .await?;
    let locked = super::memory_timeseries::lock_prepared_memory_admission(tx, prepared).await?;
    let locked = super::memory_timeseries::claim_prepared_memory_admission(tx, locked).await?;
    if let super::memory_timeseries::LockedPreparedMemoryAdmission::Replay(mut outcome) = locked {
        outcome.cited_object_id =
            citation_object_for_t(tx, owner.into_inner(), outcome.memory_id).await?;
        return Ok((outcome, None, draft.blob_id));
    }

    let occurred_at = locked.occurred_at();
    let mut write = (*draft).clone();
    if write.blob_id.is_none() {
        write.blob_id = persist_citation_timeseries(tx, owner, draft, options.citation).await?;
    }
    let content_id = match (content.content_id, content.payloads) {
        (Some(content_id), _) => Some(content_id),
        (None, Some(payloads)) => {
            crate::verbs::content::ensure_content_from_payloads(
                tx,
                owner.into_inner(),
                crate::pg_enums::PgMemoryKind::from(draft.kind),
                draft.schema_id.as_str(),
                payloads,
            )
            .await?
        }
        (None, None) => None,
    };
    let outcome = super::memory_timeseries::materialize_locked_memory_admission(
        tx,
        locked,
        write.blob_id,
        content_id,
    )
    .await?;
    Ok((outcome, occurred_at, write.blob_id))
}

#[cfg(test)]
mod citation_tests {
    use super::{StorageError, UploadStatus, check_staged_upload};

    #[test]
    fn upload_citation_outcomes_match_ledger_vectors() {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../../core/tests/ledger_vectors.json"))
                .expect("ledger vectors are valid JSON");
        let rows = vectors["Proxiima.Citations.uploadSupportsCitation"]
            .as_array()
            .expect("upload citation vectors");
        assert_eq!(rows.len(), 5);
        for row in rows {
            let lookup = &row["in"][0];
            let status = if lookup == "missing" {
                None
            } else {
                Some(match lookup["found"][0].as_str() {
                    Some("pending") => UploadStatus::Pending,
                    Some("completed") => UploadStatus::Completed,
                    Some("aborted") => UploadStatus::Aborted,
                    Some("expired") => UploadStatus::Expired,
                    other => panic!("unknown upload status: {other:?}"),
                })
            };
            let outcome = match check_staged_upload(status) {
                Ok(()) => "supported",
                Err(StorageError::Conflict(_)) => "terminalConflict",
                Err(StorageError::ConstraintViolation(_)) => "missing",
                Err(other) => panic!("unexpected citation error: {other:?}"),
            };
            assert_eq!(row["out"], outcome, "{status:?}");
        }
    }
}
