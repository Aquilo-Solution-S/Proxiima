//! Operator-derived memory append verb.
//!
//! Crate-internal throughout: this is the body of the `MemoryWritePort` /
//! `WriteSession` derive implementations in `crate::ports`. A derived write
//! reaches it through `Engine::derive_memory` or
//! `UnitOfWork::derive_memory`, which is the one path that runs origin
//! validation, reference-kind validation, the sidecar + projection insert,
//! and the declared-index assertion as a unit.

use std::collections::{BTreeMap, BTreeSet};

use proxiima_core::SqlText;
use proxiima_core::storage_ports::OwnerWritePermit;
use proxiima_core::verbs::fact_ingest::FactIngestOutcome;
use proxiima_core::{
    EdgeEndpoint, EdgeKind, EntityKind, MemoryId, MemoryPinField, OperatorPhase, OwnerId,
    ReplayDrift, RevisedVersion, SchemaId, SchemaVersion, SidecarPayload, StorageError,
};
use sqlx::{Acquire, Postgres, Row, Transaction};

use crate::error::map_err;
use crate::pg_enums::PgMemoryKind;
use crate::sidecars::PgSidecarFuture;

type InputProofRow = (uuid::Uuid, EntityKind, Option<uuid::Uuid>, bool, bool);

#[derive(Debug, Clone)]
pub(crate) struct DerivedDraft<'a> {
    pub(crate) store_number: u16,
    pub memory_id: uuid::Uuid,
    pub owner: OwnerId,
    pub kind: EntityKind,
    pub schema_id: SchemaId,
    pub schema_version: SchemaVersion,
    pub text: String,
    /// Prior `t` this write revises. Resolved to its `handle` in this
    /// transaction so the write lands as a later `t` on the same series —
    /// that later `t` *is* the supersession. No column records it and no
    /// edge is written. `None` mints a new series.
    pub supersedes: Option<RevisedVersion>,
    /// Resolved text-search configuration name. The deployment-default
    /// sentinel resolves to `proxiima_core.lexical_config()`; `None` is no
    /// language at all, which a `LanguagePolicy::PerRow` schema refuses
    /// (see `PgSidecarWriter::insert_memory_sidecar`).
    pub lexical_language: Option<&'a str>,
    /// Spaces selected by the schema and write route. Jobs are queued in
    /// this memory transaction; no spaces request no work.
    pub queued_spaces: &'a proxiima_core::WriteSpaces,
    pub guided_by: &'a [proxiima_core::GoalId],
    /// Tool `idempotency_key` ledger entry, when the caller supplied one.
    pub request: Option<proxiima_core::verbs::idempotency::RequestKey>,
}

impl<'a> DerivedDraft<'a> {
    pub(crate) fn from_request(
        req: &proxiima_core::AuthorDerivedRequest<'a>,
        store_number: u16,
    ) -> Self {
        Self {
            store_number,
            memory_id: req.memory_id.into_inner(),
            owner: req.owner,
            kind: req.kind,
            schema_id: req.schema_id.clone(),
            schema_version: req.schema_version,
            text: req.text.clone(),
            supersedes: req.supersedes,
            lexical_language: req.lexical_language,
            queued_spaces: req.queued_spaces,
            guided_by: req.guided_by,
            request: req.request.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct DerivedOutcome {
    pub memory_id: MemoryId,
    pub idempotent_replay: bool,
    /// The replay matched a forgotten memory: nothing was written and it
    /// stays forgotten.
    pub forgotten: bool,
    /// The series head this write displaced (`FactIngestOutcome::displaced`).
    pub displaced: Option<MemoryId>,
}

/// A derived write that reaches the admission answers with its outcome; a
/// lost request-ledger race answers with the replay it found, forgotten or not.
impl From<FactIngestOutcome> for DerivedOutcome {
    fn from(outcome: FactIngestOutcome) -> Self {
        Self {
            memory_id: outcome.memory_id,
            idempotent_replay: outcome.idempotent_replay,
            forgotten: outcome.forgotten,
            displaced: outcome.displaced,
        }
    }
}

/// This transaction holds the derived draft's Owner's route revision lock
/// shared, with the Owner's minimum route revision checked: only
/// [`admit_derived_route_tx`] makes one. Every lock a derived write takes on
/// the Owner's rows needs it, so none comes before that lock, which a purge
/// takes first (`crate::verbs::fact_embeddings`). A revision that held its
/// prior row while it waited for the lock would close a cycle with a purge
/// that holds the lock and waits for an owner erase's fence, and the erase,
/// which waits for the row.
///
/// It carries what the write owes the Owner's route row
/// (`crate::verbs::fact_embeddings::RouteAdmission`), which [`Self::persist`]
/// writes once the derived write succeeded, so a write refused after its
/// admission, such as one whose prior was forgotten, raises no minimum and
/// routes no retired space again in a unit of work that commits.
#[must_use = "a derived write's route admission writes its floor raise only through `persist`, \
              once the write succeeded"]
#[derive(Debug)]
pub(crate) struct DerivedRouteAdmitted(crate::verbs::fact_embeddings::RouteAdmission);

impl DerivedRouteAdmitted {
    /// Write what the derived write owes the Owner's route row, after it
    /// succeeded.
    ///
    /// # Errors
    ///
    /// Storage errors from the writes.
    pub(crate) async fn persist(
        self,
        tx: &mut Transaction<'_, Postgres>,
    ) -> Result<(), StorageError> {
        self.0.persist(tx.as_mut()).await
    }
}

/// Admit `draft`'s write before any other lock its transaction takes
/// ([`DerivedRouteAdmitted`]), and outside any savepoint, whose rollback
/// would release the lock.
///
/// # Errors
///
/// As `crate::verbs::fact_embeddings::admit_route_revision_tx`.
pub(crate) async fn admit_derived_route_tx(
    tx: &mut Transaction<'_, Postgres>,
    draft: &DerivedDraft<'_>,
) -> Result<DerivedRouteAdmitted, StorageError> {
    Ok(DerivedRouteAdmitted(
        crate::verbs::fact_embeddings::admit_route_revision_tx(
            tx.as_mut(),
            &draft.owner,
            draft.queued_spaces,
        )
        .await?,
    ))
}

/// Admit an owner-written derived `draft` of `req` ([`admit_derived_route_tx`]),
/// then check its retained pins against the prior row and its new pins as
/// ordinary source reads, all in this transaction: the standalone port's and
/// the write session's path. Goal work admits first too, but checks its pins
/// only after the owner fences of its Goal and sources.
///
/// # Errors
///
/// As [`admit_derived_route_tx`], [`validate_retained_pins_in_tx`],
/// [`validate_derived_origins_in_tx`] and
/// [`validate_derived_reference_kinds_in_tx`].
pub(crate) async fn admit_owner_derived_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    draft: &DerivedDraft<'_>,
    req: &proxiima_core::AuthorDerivedRequest<'_>,
) -> Result<DerivedRouteAdmitted, StorageError> {
    let admitted = admit_derived_route_tx(tx, draft).await?;
    validate_retained_pins_in_tx(tx, &admitted, draft, req.retained_pins).await?;
    let origins = new_origins(req.origins, req.retained_pins);
    let references = new_references(req.references, req.retained_pins);
    validate_derived_origins_in_tx(tx, draft, &origins, &references).await?;
    validate_derived_reference_kinds_in_tx(tx, draft, &origins, &references).await?;
    Ok(admitted)
}

/// Content resolution is shared with the Fact routes and lives with the
/// admission row it resolves against.
pub(crate) use super::memory_timeseries::ContentResolution;

#[derive(Debug, Clone, Copy)]
pub(crate) struct DerivedAdmissionInput<'a> {
    pub(crate) origins: &'a [EdgeEndpoint],
    pub(crate) references: &'a [EdgeEndpoint],
    pub(crate) sidecar_tables: &'a [String],
    /// The spiice-declared lifecycle scopes this derived payload belongs to,
    /// already sorted and deduplicated. A derived Abstraction or Perspective
    /// is as much an admission into its scope as a Fact is, so it takes the
    /// same fence in the same place.
    pub(crate) scopes: &'a [crate::access::scope_surfaces::ScopeFenceTarget],
    pub(crate) content: ContentResolution<'a>,
}

/// Retained pins are already witnessed by the exact forked prior. They are
/// checked against that row in this transaction, then omitted from ordinary
/// live-read validation; every other pin remains an ordinary source read.
pub(crate) fn new_origins(
    pins: &[EdgeEndpoint],
    retained: Option<&proxiima_core::RetainedPins>,
) -> Vec<EdgeEndpoint> {
    pins.iter()
        .copied()
        .filter(|pin| retained.is_none_or(|kept| !kept.origins().contains(pin)))
        .collect()
}

pub(crate) fn new_references(
    pins: &[EdgeEndpoint],
    retained: Option<&proxiima_core::RetainedPins>,
) -> Vec<EdgeEndpoint> {
    pins.iter()
        .copied()
        .filter(|pin| {
            retained.is_none_or(|kept| {
                if let proxiima_core::EntityRef::Goal(id) = pin.entity() {
                    !kept.goal_references().contains(&id)
                } else {
                    !kept.references().contains(pin)
                }
            })
        })
        .collect()
}

pub(crate) async fn validate_retained_pins_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    _admitted: &DerivedRouteAdmitted,
    draft: &DerivedDraft<'_>,
    retained: Option<&proxiima_core::RetainedPins>,
) -> Result<(), StorageError> {
    // `Proxiima.Edges.pinAdmissionWitness`.
    let Some(retained) = retained else {
        return Ok(());
    };
    let prior = draft
        .supersedes
        .map(RevisedVersion::memory_id)
        .ok_or_else(|| {
            StorageError::ConstraintViolation("retained pins require a revision prior".into())
        })?;
    if retained.prior() != prior
        || retained.owner() != draft.owner
        || retained.kind().entity_kind() != draft.kind
    {
        return Err(StorageError::ConstraintViolation(
            "retained pins do not match revision destination".into(),
        ));
    }
    let row = sqlx::query(
        "SELECT owner_id, forked_from, kind, origins, refs, goal_refs
         FROM proxiima_core.memory
         WHERE t=$1 AND forgotten_at IS NULL
         FOR SHARE",
    )
    .bind(prior.into_inner())
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_err)?
    .ok_or_else(|| {
        StorageError::ConstraintViolation("retained revision prior is unavailable".into())
    })?;
    let owner = OwnerId::new(row.get("owner_id"));
    let stored_kind: PgMemoryKind = row.try_get("kind").map_err(map_err)?;
    let forked_from: Option<uuid::Uuid> = row.get("forked_from");
    let origins: Vec<uuid::Uuid> = row.get("origins");
    let references: Vec<uuid::Uuid> = row.get("refs");
    let goal_references: Vec<uuid::Uuid> = row.get("goal_refs");
    if owner != retained.owner()
        || stored_kind != PgMemoryKind::from(retained.kind())
        || forked_from != Some(retained.forked_from().into_inner())
        || origins
            != retained
                .origins()
                .iter()
                .filter_map(|endpoint| endpoint.memory_id())
                .map(MemoryId::into_inner)
                .collect::<Vec<_>>()
        || references
            != retained
                .references()
                .iter()
                .filter_map(|endpoint| endpoint.memory_id())
                .map(MemoryId::into_inner)
                .collect::<Vec<_>>()
        || goal_references
            != retained
                .goal_references()
                .iter()
                .map(|id| id.into_inner())
                .collect::<Vec<_>>()
    {
        return Err(StorageError::Retryable(
            "retained revision pins changed".into(),
        ));
    }
    Ok(())
}

async fn append_derived_timeseries(
    tx: &mut Transaction<'_, Postgres>,
    _admitted: &DerivedRouteAdmitted,
    draft: &DerivedDraft<'_>,
    writer: proxiima_core::WriterAttribution,
    reads: &proxiima_core::BoundReadSet,
    input: DerivedAdmissionInput<'_>,
    sidecar: impl for<'t> FnOnce(
        &'t mut Transaction<'_, Postgres>,
        &'t DerivedOutcome,
    ) -> PgSidecarFuture<'t>,
) -> Result<DerivedOutcome, StorageError> {
    let mut retried_collision = false;
    let outcome = loop {
        let mut attempt = tx.begin().await.map_err(map_err)?;
        match admit_derived(&mut attempt, draft, writer, reads, input).await {
            Ok(outcome) => {
                attempt.commit().await.map_err(map_err)?;
                break outcome;
            }
            Err(StorageError::MemoryIdCollision) if !retried_collision => {
                attempt.rollback().await.map_err(map_err)?;
                retried_collision = true;
            }
            Err(StorageError::MemoryIdCollision) => return Err(crate::error::collision_exhausted()),
            Err(error) => return Err(error),
        }
    };
    if outcome.idempotent_replay {
        return Ok(outcome);
    }
    sidecar(tx, &outcome).await?;
    if !outcome.idempotent_replay {
        enqueue_derived_embedding_jobs(tx, draft, outcome.memory_id).await?;
    }
    Ok(outcome)
}

fn derived_kind(draft: &DerivedDraft<'_>) -> Result<PgMemoryKind, StorageError> {
    proxiima_core::MemoryKind::of(draft.kind)
        .map(PgMemoryKind::from)
        .ok_or_else(|| StorageError::ConstraintViolation("derived write cannot be a Goal".into()))
}

async fn admit_derived(
    tx: &mut Transaction<'_, Postgres>,
    draft: &DerivedDraft<'_>,
    writer: proxiima_core::WriterAttribution,
    reads: &proxiima_core::BoundReadSet,
    input: DerivedAdmissionInput<'_>,
) -> Result<DerivedOutcome, StorageError> {
    let kind = derived_kind(draft)?;
    // Supersession takes the target version's existing series handle and writes no supersession pin.
    let handle = if let Some(prior) = draft.supersedes.map(RevisedVersion::memory_id) {
        let prior_handle: Option<uuid::Uuid> = sqlx::query_scalar(
            "SELECT handle FROM proxiima_core.live_memory
              WHERE t = $1 AND owner_id = $2",
        )
        .bind(prior.into_inner())
        .bind(draft.owner.into_inner())
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_err)?;
        prior_handle.ok_or_else(|| {
            StorageError::ConstraintViolation(
                "supersedes target is not an owned entity of the same owner".into(),
            )
        })?
    } else {
        draft.memory_id
    };
    if let Some(request) = draft.request.as_ref() {
        match super::request_keys::judge_request(tx, &draft.owner, request).await? {
            proxiima_core::verbs::idempotency::KeyVerdict::Replay(replay) => {
                return Ok(DerivedOutcome {
                    memory_id: proxiima_core::MemoryId::new(replay.memory_id),
                    idempotent_replay: true,
                    forgotten: replay.forgotten,
                    displaced: None,
                });
            }
            proxiima_core::verbs::idempotency::KeyVerdict::Fresh => {}
        }
    } else if let Some(replay) =
        try_derived_replay(tx, handle, draft, kind, input.origins, input.references).await?
    {
        return Ok(replay);
    }
    let mut cmd = derived_memory_command(draft, handle, kind);
    if let Some(request) = draft.request.as_ref() {
        cmd = cmd.request_key(request.clone());
    }
    let prepared = super::memory_timeseries::prepare_derived_memory_admission(
        tx,
        super::memory_timeseries::MemoryAdmissionDraft {
            store_number: draft.store_number,
            natural_key: None,
            owner: &draft.owner,
            writer,
            draft: &cmd,
            origins: input.origins,
            references: input.references,
            sidecar_tables: input.sidecar_tables,
            scopes: input.scopes,
            payloads: input.content.payloads.unwrap_or_default(),
            reads,
        },
        draft.supersedes,
        draft.guided_by,
    )
    .await?;
    let locked = super::memory_timeseries::lock_prepared_memory_admission(tx, prepared).await?;
    // A concurrent writer can commit between the first replay probe and
    // preparation. Preparation then observes its head and legitimately
    // passes the locked head comparison. Recheck under the existing fences
    // and handle/lifecycle locks before materializing another version.
    // When a request key is present the ledger (via claim) is the authority.
    if draft.request.is_none()
        && let Some(replay) =
            try_derived_replay(tx, handle, draft, kind, input.origins, input.references).await?
    {
        return Ok(replay);
    }
    let locked = super::memory_timeseries::claim_prepared_memory_admission(tx, locked).await?;
    let content_id = resolve_derived_content_id(
        tx,
        draft,
        kind,
        input.content.content_id,
        input.content.payloads,
    )
    .await?;
    super::memory_timeseries::materialize_locked_memory_admission(tx, locked, None, content_id)
        .await
        .map(DerivedOutcome::from)
}

/// A replay of the write that made the series head answers with that head,
/// also when it is forgotten, and a replay of a forgotten older version
/// answers with that version: the probe always runs in the lifecycle scope,
/// so forgotten rows' pins are compared like live ones, and a match
/// answers `forgotten` without writing (#488 "a replay answers, it does not
/// revive"). Without the scope the forgotten row's pins read as empty, the
/// comparison failed, and the write appended a new live version.
async fn try_derived_replay(
    tx: &mut Transaction<'_, Postgres>,
    handle: uuid::Uuid,
    draft: &DerivedDraft<'_>,
    kind: PgMemoryKind,
    origins: &[EdgeEndpoint],
    references: &[EdgeEndpoint],
) -> Result<Option<DerivedOutcome>, StorageError> {
    if draft.supersedes.is_some() {
        return Ok(None);
    }
    let lifecycle = crate::lifecycle_scope::PgLifecycleScope::enter(tx.as_mut()).await?;
    let result = derived_replay_in_lifecycle(tx, handle, draft, kind, origins, references).await;
    lifecycle.finish(tx.as_mut(), result).await
}

async fn derived_replay_in_lifecycle(
    tx: &mut Transaction<'_, Postgres>,
    handle: uuid::Uuid,
    draft: &DerivedDraft<'_>,
    kind: PgMemoryKind,
    origins: &[EdgeEndpoint],
    references: &[EdgeEndpoint],
) -> Result<Option<DerivedOutcome>, StorageError> {
    // `Proxiima.Memory.derivedHeadAction`.
    {
        let existing = load_derived_replay_head(tx, handle, draft, kind).await?;
        if let Some((t, forgotten)) = existing {
            let stored_origins = load_pin_ids(tx, t, MemoryPinField::Origins).await?;
            let incoming_origins = pin_memory_ids(origins);
            if stored_origins == incoming_origins {
                let stored_refs = load_pin_ids(tx, t, MemoryPinField::Refs).await?;
                let stored_goal_refs = load_pin_ids(tx, t, MemoryPinField::GoalRefs).await?;
                let (refs, goal_refs) = super::memory_timeseries::pin_reference_ids(references);
                let stored_guided_by = load_pin_ids(tx, t, MemoryPinField::GuidedBy).await?;
                let guided_by: Vec<uuid::Uuid> =
                    draft.guided_by.iter().map(|id| id.into_inner()).collect();
                if stored_refs != refs || stored_goal_refs != goal_refs {
                    return Err(StorageError::ReplayChanged(ReplayDrift::DerivedRefs));
                }
                if stored_guided_by != guided_by {
                    return Ok(None);
                }
                return Ok(Some(DerivedOutcome {
                    memory_id: MemoryId::new(t),
                    idempotent_replay: true,
                    forgotten,
                    displaced: None,
                }));
            }
        }
    }
    // Forget moves the head back to the newest live version, so a replay of
    // a forgotten older-than-head write no longer meets it at the head
    // (#488 review r3). It still answers: any forgotten version with the
    // same pins is that write. A live non-head version that matches is not
    // a replay; re-deriving it appends a version that becomes head, as
    // before #488.
    let incoming_origins = pin_memory_ids(origins);
    let forgotten_version: Option<uuid::Uuid> = sqlx::query_scalar(
        "SELECT t FROM proxiima_core.memory_including_forgotten
          WHERE handle = $1 AND owner_id = $2
            AND kind = $3::proxiima_core.memory_kind AND schema_id = $4
            AND forgotten_at IS NOT NULL AND origins = $5::uuid[]
          ORDER BY t DESC
          LIMIT 1",
    )
    .bind(handle)
    .bind(draft.owner.into_inner())
    .bind(kind)
    .bind(draft.schema_id.as_str())
    .bind(&incoming_origins)
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_err)?;
    if let Some(t) = forgotten_version {
        let stored_refs = load_pin_ids(tx, t, MemoryPinField::Refs).await?;
        let stored_goal_refs = load_pin_ids(tx, t, MemoryPinField::GoalRefs).await?;
        let (refs, goal_refs) = super::memory_timeseries::pin_reference_ids(references);
        let stored_guided_by = load_pin_ids(tx, t, MemoryPinField::GuidedBy).await?;
        let guided_by: Vec<uuid::Uuid> = draft.guided_by.iter().map(|id| id.into_inner()).collect();
        if stored_refs != refs || stored_goal_refs != goal_refs {
            return Err(StorageError::ReplayChanged(ReplayDrift::DerivedRefs));
        }
        if stored_guided_by != guided_by {
            return Ok(None);
        }
        return Ok(Some(DerivedOutcome {
            memory_id: MemoryId::new(t),
            idempotent_replay: true,
            forgotten: true,
            displaced: None,
        }));
    }
    Ok(None)
}

async fn load_derived_replay_head(
    tx: &mut Transaction<'_, Postgres>,
    handle: uuid::Uuid,
    draft: &DerivedDraft<'_>,
    kind: PgMemoryKind,
) -> Result<Option<(uuid::Uuid, bool)>, StorageError> {
    sqlx::query_as(
        "SELECT h.t, m.forgotten_at IS NOT NULL
           FROM proxiima_core.memory_head h
           JOIN proxiima_core.memory_including_forgotten m ON m.t = h.t
          WHERE h.handle = $1 AND h.owner_id = $2
            AND h.kind = $3::proxiima_core.memory_kind AND h.schema_id = $4",
    )
    .bind(handle)
    .bind(draft.owner.into_inner())
    .bind(kind)
    .bind(draft.schema_id.as_str())
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_err)
}

fn derived_memory_command(
    draft: &DerivedDraft<'_>,
    handle: uuid::Uuid,
    kind: PgMemoryKind,
) -> proxiima_core::verbs::fact_ingest::FactWriteCommand {
    proxiima_core::verbs::fact_ingest::FactWriteCommand {
        schema_id: draft.schema_id.clone(),
        schema_version: draft.schema_version,
        handle: Some(handle),
        source_id: None,
        ingest_key: None,
        payload: Vec::new(),
        rendered_text: Some(draft.text.clone()),
        lexical_language: draft.lexical_language.map(str::to_string),
        receipt: None,
        occurred_at: None,
        citation: None,
        // The authorized endpoint slices below are the sole pin source. Keep
        // compatibility fields empty so this backend cannot accidentally
        // persist an unverified draft projection.
        additional_references: Vec::new(),
        refs: Vec::new(),
        blob_id: None,
        kind: kind.into(),
        request: None,
    }
}

async fn enqueue_derived_embedding_jobs(
    tx: &mut Transaction<'_, Postgres>,
    draft: &DerivedDraft<'_>,
    memory_id: MemoryId,
) -> Result<(), StorageError> {
    crate::verbs::fact_embeddings::enqueue_embedding_jobs_in_tx(
        tx,
        draft.owner.into_inner(),
        &[memory_id.into_inner()],
        draft.queued_spaces.spaces(),
    )
    .await
}

async fn resolve_derived_content_id(
    tx: &mut Transaction<'_, Postgres>,
    draft: &DerivedDraft<'_>,
    kind: PgMemoryKind,
    content_id: Option<uuid::Uuid>,
    content_payloads: Option<&[SidecarPayload]>,
) -> Result<Option<uuid::Uuid>, StorageError> {
    if let Some(id) = content_id {
        return Ok(Some(id));
    }
    if kind == PgMemoryKind::Fact {
        return Ok(None);
    }
    let owner_id =
        crate::access::owner_registry::ensure_owner_row(tx.as_mut(), &draft.owner).await?;
    if let Some(payloads) = content_payloads {
        return super::content::ensure_content_from_payloads(
            tx,
            owner_id,
            kind,
            draft.schema_id.as_str(),
            payloads,
        )
        .await;
    }
    Ok(Some(
        super::content::ensure_text_content(
            tx,
            owner_id,
            kind.label(),
            draft.schema_id.as_str(),
            draft.text.as_bytes(),
        )
        .await?,
    ))
}

/// Append one Derived row, optional typed sidecar, and one change event,
/// resolving typed Content from the admission's payloads after the complete
/// lifecycle target set is held.
///
/// # Errors
///
/// Returns storage constraint/internal errors from Postgres.
pub(crate) async fn append_derived_with_content_payloads_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    admitted: &DerivedRouteAdmitted,
    permit: &OwnerWritePermit,
    draft: &DerivedDraft<'_>,
    input: DerivedAdmissionInput<'_>,
    sidecar: impl for<'t> FnOnce(
        &'t mut Transaction<'_, Postgres>,
        &'t DerivedOutcome,
    ) -> PgSidecarFuture<'t>,
) -> Result<DerivedOutcome, StorageError> {
    validate_permit_owner(permit, &draft.owner)?;
    let writer = crate::owner_scope::require_owner_scope(permit.owner_scope())?.writer();
    append_derived_timeseries(tx, admitted, draft, writer, permit.reads(), input, sidecar).await
}

/// Goal-work admission uses the same typed pipeline after the Goal permit has
/// already been checked by the Engine and storage command port. It deliberately
/// does not manufacture an `OwnerWritePermit`.
pub(crate) async fn append_goal_work_with_content_payloads_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    admitted: &DerivedRouteAdmitted,
    permit: &proxiima_core::GoalWorkPermit,
    draft: &DerivedDraft<'_>,
    input: DerivedAdmissionInput<'_>,
    sidecar: impl for<'t> FnOnce(
        &'t mut Transaction<'_, Postgres>,
        &'t DerivedOutcome,
    ) -> PgSidecarFuture<'t>,
) -> Result<DerivedOutcome, StorageError> {
    if draft.owner != permit.owner() {
        return Err(StorageError::ConstraintViolation(
            "Goal work owner mismatch".into(),
        ));
    }
    let writer = permit.command().scope().writer();
    append_derived_timeseries(tx, admitted, draft, writer, permit.reads(), input, sidecar).await
}

/// Count declared pins; on replay, re-read stored `origins`/`refs` and
/// refuse a different set.
///
/// Shared by the spiice-SDK tier and the engine port. The replay
/// decision (same handle, same origins) lives in
/// [`append_derived_timeseries`]; this re-checks so a caller that got
/// `idempotent_replay` cannot report a pin set the row does not have.
///
/// # Errors
///
/// `Conflict` when a replay's stored pins differ from the declaration.
/// Storage errors from Postgres.
pub(crate) async fn assert_derived_index_rows(
    tx: &mut Transaction<'_, Postgres>,
    draft: &DerivedDraft<'_>,
    outcome: &DerivedOutcome,
    origins: &[EdgeEndpoint],
    references: &[EdgeEndpoint],
) -> Result<usize, StorageError> {
    let _ = draft;
    if outcome.idempotent_replay {
        let t = outcome.memory_id.into_inner();
        // A forgotten memory's row is hidden from owner reads; its pins are
        // re-read in the lifecycle scope, as the replay probe read them.
        let (stored_origins, stored_refs, stored_goal_refs, stored_guided_by) = if outcome.forgotten
        {
            let lifecycle = crate::lifecycle_scope::PgLifecycleScope::enter(tx.as_mut()).await?;
            let stored = load_stored_pins(tx, t).await;
            lifecycle.finish(tx.as_mut(), stored).await?
        } else {
            load_stored_pins(tx, t).await?
        };
        let (refs, goal_refs) = super::memory_timeseries::pin_reference_ids(references);
        let guided_by: Vec<uuid::Uuid> = draft.guided_by.iter().map(|id| id.into_inner()).collect();
        if stored_origins != pin_memory_ids(origins)
            || stored_refs != refs
            || stored_goal_refs != goal_refs
            || stored_guided_by != guided_by
        {
            return Err(StorageError::ReplayChanged(ReplayDrift::DerivedIndexRows));
        }
    }
    Ok(origins
        .len()
        .saturating_add(references.len())
        .saturating_add(draft.guided_by.len()))
}

type StoredPins = (
    Vec<uuid::Uuid>,
    Vec<uuid::Uuid>,
    Vec<uuid::Uuid>,
    Vec<uuid::Uuid>,
);

async fn load_stored_pins(
    tx: &mut Transaction<'_, Postgres>,
    t: uuid::Uuid,
) -> Result<StoredPins, StorageError> {
    Ok((
        load_pin_ids(tx, t, MemoryPinField::Origins).await?,
        load_pin_ids(tx, t, MemoryPinField::Refs).await?,
        load_pin_ids(tx, t, MemoryPinField::GoalRefs).await?,
        load_pin_ids(tx, t, MemoryPinField::GuidedBy).await?,
    ))
}

/// What a replay of `request` answers, read from the request ledger and the
/// row it claims. It names no input of the write, so it answers whatever has
/// happened to them since.
///
/// # Errors
///
/// `IdempotencyConflict` when the key names other content. Storage errors from
/// Postgres.
pub(crate) async fn stored_replay_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    request: &proxiima_core::RequestKey,
) -> Result<Option<proxiima_core::AuthorDerivedOutcome>, StorageError> {
    let proxiima_core::verbs::idempotency::KeyVerdict::Replay(replay) =
        super::request_keys::judge_request(tx, owner, request).await?
    else {
        return Ok(None);
    };
    let t = replay.memory_id;
    // The row may be forgotten since.
    let lifecycle = crate::lifecycle_scope::PgLifecycleScope::enter(tx.as_mut()).await?;
    let edge_count = stored_edge_count(tx, t).await;
    let edge_count = lifecycle.finish(tx.as_mut(), edge_count).await?;
    Ok(Some(proxiima_core::AuthorDerivedOutcome {
        memory_id: MemoryId::new(t),
        idempotent_replay: true,
        forgotten: replay.forgotten,
        displaced: None,
        edge_count,
        embedding_deferred: false,
    }))
}

/// The count [`assert_derived_index_rows`] and [`record_external_edges`]
/// answered for the write of `t`.
async fn stored_edge_count(
    tx: &mut Transaction<'_, Postgres>,
    t: uuid::Uuid,
) -> Result<usize, StorageError> {
    let (origins, refs, goal_refs, guided_by) = load_stored_pins(tx, t).await?;
    let external: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM proxiima_core.memory_external_origin
          WHERE t = $1 AND edge_kind <> $2",
    )
    .bind(t)
    .bind(EdgeKind::Read.as_str())
    .fetch_one(&mut **tx)
    .await
    .map_err(map_err)?;
    let external = usize::try_from(external)
        .map_err(|_| crate::error::internal("negative external edge count"))?;
    Ok(origins.len() + refs.len() + goal_refs.len() + guided_by.len() + external)
}

/// Record the other-store edges of a fresh derived row (`origin` for its
/// remote sources, `reference` for its remote subjects, #480), or check a
/// replay declares the same rows, kinds included, as its first write. No
/// constraint looks at the remote side. The row keys on `(t, memory)`: a
/// declared edge replaces the `read` row the admission recorded for the same
/// memory (#677), so a memory both read and declared is stored once, as the
/// declared edge; a replay compares only declared edges, as it ignores the
/// read set.
///
/// # Errors
///
/// `Conflict` when a replay's stored external edges differ from the
/// declaration. Storage errors from Postgres.
pub(crate) async fn record_external_edges(
    tx: &mut Transaction<'_, Postgres>,
    outcome: &DerivedOutcome,
    origins: &[uuid::Uuid],
    references: &[uuid::Uuid],
) -> Result<usize, StorageError> {
    let t = outcome.memory_id.into_inner();
    let declared: BTreeSet<(uuid::Uuid, String)> = origins
        .iter()
        .map(|id| (*id, EdgeKind::Origin.as_str().to_owned()))
        .chain(
            references
                .iter()
                .map(|id| (*id, EdgeKind::Reference.as_str().to_owned())),
        )
        .collect();
    if outcome.idempotent_replay {
        // `Proxiima.Edges.externalReplayKinds`.
        // A forgotten memory's edges are hidden from owner reads; the replay
        // compares them in the lifecycle scope, as it compared the pins.
        let lifecycle = if outcome.forgotten {
            Some(crate::lifecycle_scope::PgLifecycleScope::enter(tx.as_mut()).await?)
        } else {
            None
        };
        let stored: Result<Vec<(uuid::Uuid, String)>, StorageError> = sqlx::query_as(
            "SELECT memory, edge_kind FROM proxiima_core.memory_external_origin
              WHERE t = $1 AND edge_kind <> $2",
        )
        .bind(t)
        .bind(EdgeKind::Read.as_str())
        .fetch_all(&mut **tx)
        .await
        .map_err(map_err);
        let stored = match lifecycle {
            Some(lifecycle) => lifecycle.finish(tx.as_mut(), stored).await?,
            None => stored?,
        };
        let stored: BTreeSet<(uuid::Uuid, String)> = stored.into_iter().collect();
        if stored != declared {
            return Err(StorageError::ReplayChanged(
                ReplayDrift::DerivedExternalEdges,
            ));
        }
        return Ok(declared.len());
    }
    if declared.is_empty() {
        return Ok(0);
    }
    let (memories, kinds): (Vec<uuid::Uuid>, Vec<String>) = declared.iter().cloned().unzip();
    sqlx::query(
        "INSERT INTO proxiima_core.memory_external_origin (t, memory, edge_kind)
         SELECT $1, edge.memory, edge.kind
           FROM unnest($2::uuid[], $3::text[]) AS edge(memory, kind)
         ON CONFLICT (t, memory) DO UPDATE SET edge_kind = EXCLUDED.edge_kind
          WHERE proxiima_core.memory_external_origin.edge_kind = $4",
    )
    .bind(t)
    .bind(&memories)
    .bind(&kinds)
    .bind(EdgeKind::Read.as_str())
    .execute(&mut **tx)
    .await
    .map_err(map_err)?;
    Ok(declared.len())
}

/// Origins as the write path persists them: declaration order, duplicates
/// dropped. Comparing a replay against a non-deduplicating projection would
/// miss the replay and append a second version of the same declaration.
fn pin_memory_ids(pins: &[EdgeEndpoint]) -> Vec<uuid::Uuid> {
    let mut ids = Vec::with_capacity(pins.len());
    for id in pins
        .iter()
        .filter_map(|ep| ep.memory_id().map(MemoryId::into_inner))
    {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids
}

async fn load_pin_ids(
    tx: &mut Transaction<'_, Postgres>,
    t: uuid::Uuid,
    field: MemoryPinField,
) -> Result<Vec<uuid::Uuid>, StorageError> {
    let mut sql = SqlText::new("SELECT unnest(");
    sql.push_text(&crate::pin_fields::pin_ids("", field))
        .push(") FROM proxiima_core.memory_including_forgotten WHERE t = $1");
    sqlx::query_scalar(sql)
        .bind(t)
        .fetch_all(&mut **tx)
        .await
        .map_err(map_err)
}

fn validate_permit_owner(permit: &OwnerWritePermit, owner: &OwnerId) -> Result<(), StorageError> {
    if permit.owner() == owner {
        Ok(())
    } else {
        Err(StorageError::ConstraintViolation(
            "derived draft owner does not match owner write permit".into(),
        ))
    }
}

/// Shared origin validation for the storage and write-session authoring paths.
///
/// Each origin must name a unique memory row present in `proxiima_core.memory`.
/// Its declared kind must match the stored kind and the operator phase's input
/// kind.
///
/// Empty origins declare no derivation and pass this validator. An
/// interpretation Perspective can ground through its references.
pub(crate) async fn validate_derived_origins_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    draft: &DerivedDraft<'_>,
    origins: &[EdgeEndpoint],
    references: &[EdgeEndpoint],
) -> Result<(), StorageError> {
    let input_ids = collect_operator_inputs(origins)?;
    if input_ids.is_empty() {
        return Ok(());
    }
    let phase = OperatorPhase::of_memory_output(draft.kind).ok_or_else(|| {
        StorageError::ConstraintViolation("a derived memory kind has no operator phase".into())
    })?;
    let mut rows = load_live_input_proof_rows_in_tx(tx, &input_ids).await?;
    // A replay answers even when an input was forgotten after the first
    // write (#488 review r3): the write is not repeated, so nothing new is
    // built on the forgotten input. Its inputs are proved over every row,
    // and the stored-kind checks below still apply. Any other write keeps
    // the live-only proof.
    if rows.len() != input_ids.len()
        && replays_an_existing_version(tx, draft, origins, references).await?
    {
        rows = load_replay_input_proof_rows_in_tx(tx, &input_ids).await?;
    }
    if rows.len() != input_ids.len() {
        return Err(StorageError::ConstraintViolation(
            "operator invocation inputs must exist and be live".into(),
        ));
    }
    let stored_kind: BTreeMap<uuid::Uuid, EntityKind> =
        rows.into_iter().map(|(id, kind, ..)| (id, kind)).collect();
    assert_declared_kinds_match_stored(origins, &stored_kind)?;
    // Phase contract is on the stored row. Declared kind == phase is the
    // engine manifest; spiice-SDK has no manifest, so this is its gate.
    for origin in origins {
        let Some(memory_id) = origin.memory_id() else {
            continue;
        };
        let Some(kind) = stored_kind.get(&memory_id.into_inner()).copied() else {
            continue;
        };
        if !phase.admits_input(kind) {
            return Err(StorageError::ConstraintViolation(
                "operator origin kind does not match operator phase".into(),
            ));
        }
    }
    Ok(())
}

/// Payload reference proof. Like the origin proof it is live-only: every
/// memory reference must name a live row this transaction can read, and its
/// declared kind must match the stored kind. A nonexistent, forgotten or
/// foreign (hidden by owner RLS) reference is refused.
///
/// The one exception is a replay of an existing version (#488 review r4):
/// the replay writes nothing, so it answers even when a reference was
/// forgotten since, as for origins. Its references are then proved over
/// every row in the lifecycle scope, and the kind check still applies.
pub(crate) async fn validate_derived_reference_kinds_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    draft: &DerivedDraft<'_>,
    origins: &[EdgeEndpoint],
    references: &[EdgeEndpoint],
) -> Result<(), StorageError> {
    let ids: Vec<uuid::Uuid> = references
        .iter()
        .filter_map(|endpoint| endpoint.memory_id().map(MemoryId::into_inner))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let mut stored = load_stored_memory_kinds_in_tx(tx, &ids).await?;
    if stored.len() != ids.len()
        && replays_an_existing_version(tx, draft, origins, references).await?
    {
        stored = load_replay_input_proof_rows_in_tx(tx, &ids)
            .await?
            .into_iter()
            .map(|(id, kind, ..)| (id, kind))
            .collect();
    }
    assert_declared_kinds_match_stored(references, &stored)
}

fn assert_declared_kinds_match_stored(
    pins: &[EdgeEndpoint],
    stored: &BTreeMap<uuid::Uuid, EntityKind>,
) -> Result<(), StorageError> {
    for pin in pins {
        let Some(memory_id) = pin.memory_id() else {
            continue;
        };
        match stored.get(&memory_id.into_inner()).copied() {
            Some(kind) if kind == pin.kind() => {}
            Some(_) => {
                return Err(StorageError::ConstraintViolation(
                    "declared pin kind must match the stored row".into(),
                ));
            }
            None => {
                return Err(StorageError::ConstraintViolation(
                    "operator invocation inputs must exist and be live".into(),
                ));
            }
        }
    }
    Ok(())
}

fn collect_operator_inputs(origins: &[EdgeEndpoint]) -> Result<Vec<uuid::Uuid>, StorageError> {
    let mut input_ids = Vec::new();
    let mut seen = BTreeSet::new();
    for origin in origins {
        let Some(memory_id) = origin.memory_id() else {
            return Err(StorageError::ConstraintViolation(
                "an operator provenance origin must name a memory row".into(),
            ));
        };
        if !seen.insert(memory_id) {
            return Err(StorageError::ConstraintViolation(
                "operator invocation inputs must be unique".into(),
            ));
        }
        input_ids.push(memory_id.into_inner());
    }
    Ok(input_ids)
}

/// Whether this write replays one already stored, decided like the append
/// decides it: a request key asks the ledger, which knows every version it
/// named (also a `supersedes` write, and one the head has moved past); a
/// keyless write compares its pins with the head or a forgotten version.
async fn replays_an_existing_version(
    tx: &mut Transaction<'_, Postgres>,
    draft: &DerivedDraft<'_>,
    origins: &[EdgeEndpoint],
    references: &[EdgeEndpoint],
) -> Result<bool, StorageError> {
    if let Some(request) = draft.request.as_ref() {
        return Ok(matches!(
            super::request_keys::judge_request(tx, &draft.owner, request).await?,
            proxiima_core::verbs::idempotency::KeyVerdict::Replay(_)
        ));
    }
    let kind = derived_kind(draft)?;
    Ok(
        try_derived_replay(tx, draft.memory_id, draft, kind, origins, references)
            .await?
            .is_some(),
    )
}

async fn load_replay_input_proof_rows_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    input_ids: &[uuid::Uuid],
) -> Result<Vec<InputProofRow>, StorageError> {
    let lifecycle = crate::lifecycle_scope::PgLifecycleScope::enter(tx.as_mut()).await?;
    let rows: Result<Vec<(uuid::Uuid, PgMemoryKind)>, StorageError> = sqlx::query_as(
        "SELECT m.t, m.kind
           FROM proxiima_core.memory_including_forgotten m
          WHERE m.t = ANY($1::uuid[])",
    )
    .bind(input_ids)
    .fetch_all(tx.as_mut())
    .await
    .map_err(map_err);
    let rows = lifecycle.finish(tx.as_mut(), rows).await?;
    Ok(rows
        .into_iter()
        .map(|(id, kind)| (id, kind.into(), None, true, true))
        .collect())
}

async fn load_live_input_proof_rows_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    input_ids: &[uuid::Uuid],
) -> Result<Vec<InputProofRow>, StorageError> {
    let stored = load_stored_memory_kinds_in_tx(tx, input_ids).await?;
    Ok(stored
        .into_iter()
        .map(|(id, kind)| (id, kind, None, true, true))
        .collect())
}

async fn load_stored_memory_kinds_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    ids: &[uuid::Uuid],
) -> Result<BTreeMap<uuid::Uuid, EntityKind>, StorageError> {
    if ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let rows: Vec<(uuid::Uuid, PgMemoryKind)> = sqlx::query_as(
        "SELECT m.t, m.kind
           FROM proxiima_core.live_memory m
          WHERE m.t = ANY($1::uuid[])",
    )
    .bind(ids)
    .fetch_all(&mut **tx)
    .await
    .map_err(map_err)?;
    Ok(rows
        .into_iter()
        .map(|(id, kind)| (id, kind.into()))
        .collect())
}

#[cfg(test)]
#[path = "derive_append_origins_pg_tests.rs"]
mod origins_pg_tests;

#[cfg(test)]
#[path = "derive_append_replay_pg_tests.rs"]
mod replay_pg_tests;
