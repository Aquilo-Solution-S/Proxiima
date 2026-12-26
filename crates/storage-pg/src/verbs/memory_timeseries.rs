//! Memory timeseries: the admission row every write lands, and the two
//! reads that go straight at it.
//!
//! Crate-internal write and reads: every governed write path lands its row
//! through `Proxiima.Admission.memoryWriteOrder`;
//! `ingest_fact_timeseries` composes those same phases for in-crate tests
//! only. A public door onto them is a second write path — one that skips the
//! sidecar, the projection row, the sketch and the embedding enqueue its
//! callers add. `read_memory_by_t` /
//! `read_memory_head` take the same transaction and exist to assert on that
//! row from inside the crate; the authorized read surface is the query ports.

#![allow(clippy::missing_errors_doc, clippy::doc_markdown)]

use proxiima_core::edge::EdgeEndpoint;
use proxiima_core::verbs::fact_ingest::{FactIngestOutcome, FactWriteCommand};
use proxiima_core::verbs::idempotency::KeyVerdict;
use proxiima_core::verbs::query::SidecarAtom;
use proxiima_core::{
    BoundReadSet, MemoryId, NaturalKeySnapshot, OwnerId, ReplayDrift, RevisedVersion,
    SidecarPayload, StorageError,
};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use crate::access::scope_surfaces::ScopeFenceTarget;
use crate::error::{internal, map_err};
use crate::pg_enums::PgMemoryKind;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct MemoryRow {
    pub handle: Uuid,
    pub t: Uuid,
    pub kind: String,
    pub owner_id: Uuid,
    pub by: Uuid,
    pub via: Option<Uuid>,
    pub source_id: Option<String>,
    pub ingest_key: Option<String>,
    pub origins: Vec<Uuid>,
    pub refs: Vec<Uuid>,
    pub goal_refs: Vec<Uuid>,
    pub occurred_at: Option<time::OffsetDateTime>,
}

/// The admission a write asks the timeseries to prepare: its owner and
/// authenticated writer, what it says and pins, its declared sidecars, and
/// its spiice-owned lifecycle scopes. These inputs travel together from the
/// authorizing verb to [`prepare_memory_admission_at`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct MemoryAdmissionDraft<'a> {
    pub(crate) store_number: u16,
    pub(crate) natural_key: Option<&'a MemoryNaturalKey>,
    pub(crate) owner: &'a OwnerId,
    pub(crate) writer: proxiima_core::WriterAttribution,
    pub(crate) draft: &'a FactWriteCommand,
    pub(crate) origins: &'a [EdgeEndpoint],
    pub(crate) references: &'a [EdgeEndpoint],
    /// The declared set forget will dump/delete — tables actually inserted
    /// for this `t`, never the global registry.
    pub(crate) sidecar_tables: &'a [String],
    /// The spiice-owned lifecycle scopes this admission's payloads declare,
    /// already sorted and deduplicated
    /// ([`crate::access::scope_surfaces::ScopeSurfaces::targets_for_payloads`]).
    /// Empty for a payload-less write; a write whose payload declares a
    /// scope and whose caller leaves this empty would admit a row a
    /// concurrent scope erase cannot see.
    pub(crate) scopes: &'a [ScopeFenceTarget],
    /// The typed payloads its one-line sketch is read from; without one, the
    /// draft's text is.
    pub(crate) payloads: &'a [SidecarPayload],
    /// The host's read set (#677), kept as `read` pins. Required so each
    /// admission names where its read set comes from; empty for a write no
    /// host session made.
    pub(crate) reads: &'a BoundReadSet,
}

/// Backend-only natural identity, derived from an authorization-bound typed payload.
#[derive(Debug, Clone)]
pub(crate) struct MemoryNaturalKey {
    pub(crate) sidecar_table: String,
    pub(crate) memory_key_column: String,
    pub(crate) snapshot: NaturalKeySnapshot,
    /// The writer asked for a replay whose Fact is no longer its series head
    /// to be admitted again ([`latest_observation`]).
    pub(crate) reobserve_displaced: bool,
}

/// How an admission's owner-scoped `Content` row is resolved: an id the
/// caller already holds, or the typed payloads to derive one from.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ContentResolution<'a> {
    pub(crate) content_id: Option<Uuid>,
    pub(crate) payloads: Option<&'a [SidecarPayload]>,
}

#[derive(Debug)]
pub(crate) enum PreparedMemoryAdmission {
    Replay(FactIngestOutcome),
    New(Box<PreparedMemoryAdmissionNew>),
}

/// A prepared admission whose lifecycle locks are held and whose series head
/// was validated under them, in this transaction
/// ([`lock_prepared_memory_admission`]). Materializing one
/// ([`materialize_locked_memory_admission`]) takes no lock and reads no head
/// again.
#[derive(Debug)]
pub(crate) enum LockedPreparedMemoryAdmission {
    Replay(FactIngestOutcome),
    New(LockedMemoryAdmission),
}

/// The new half of a [`LockedPreparedMemoryAdmission`]. Its field is private
/// to this module, so only [`lock_prepared_memory_admission`] makes one.
#[derive(Debug)]
pub(crate) struct LockedMemoryAdmission(Box<PreparedMemoryAdmissionNew>);

impl LockedPreparedMemoryAdmission {
    /// The occurrence time a new admission will store; `None` for a replay
    /// (which writes no row) and for an Abstraction or Perspective.
    pub(crate) fn occurred_at(&self) -> Option<time::OffsetDateTime> {
        match self {
            Self::New(locked) => locked.0.occurred_at,
            Self::Replay(_) => None,
        }
    }
}

/// Where an admission's series handle comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HandleOrigin {
    /// Minted by this admission for a new series, with or without a natural
    /// key: a natural-key miss holds that key's lock until this transaction
    /// ends. No other transaction can name the handle before this one
    /// commits, so it has no head to read and no handle lock to wait for;
    /// `memory_head_pkey` still refuses a collision.
    Minted,
    /// A new series at a reserved identity, a handle another caller can name.
    NewSeries,
    /// A handle the caller named, or a natural-key hit: the series may exist.
    Named,
}

impl HandleOrigin {
    const fn starts_series(self) -> bool {
        matches!(self, Self::Minted | Self::NewSeries)
    }
}

/// Which of an admission's owner and source fences, and its `owners` row,
/// an earlier admission already committed into this transaction. Its fields
/// are private, so only [`HeldOwnerFences::held`] answers one; the default
/// holds nothing.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct FencesHeld {
    /// The owner's shared fence is held and its `owners` row exists.
    owner: bool,
    /// The source's shared fence is held.
    source: bool,
    /// The shared fence of the request ledger's source is held.
    request: bool,
}

/// The owner fences, `owners` rows and source fences the admissions of one
/// transaction hold. A transaction-scoped advisory lock taken inside a
/// savepoint is released when that savepoint rolls back, so a caller records
/// an admission here only after its savepoint was released into the
/// transaction ([`Self::record`]).
#[derive(Debug, Default)]
pub(crate) struct HeldOwnerFences {
    owners: std::collections::BTreeSet<OwnerId>,
    sources: std::collections::BTreeSet<(OwnerId, String)>,
}

impl HeldOwnerFences {
    /// What this transaction already holds for a write of `draft` for `owner`.
    pub(crate) fn held(&self, owner: &OwnerId, draft: &FactWriteCommand) -> FencesHeld {
        let holds = |source: String| self.sources.contains(&(*owner, source));
        FencesHeld {
            owner: self.owners.contains(owner),
            source: draft.source_id.clone().is_some_and(holds),
            request: request_source(draft).is_some_and(holds),
        }
    }

    /// Whether this transaction holds `owner`'s shared fence.
    pub(crate) fn holds_owner(&self, owner: &OwnerId) -> bool {
        self.owners.contains(owner)
    }

    /// Record a new admission's fences and `owners` row: call it only once
    /// the admission's savepoint was released into the transaction, and not
    /// for a replay, which may answer before any fence.
    pub(crate) fn record(&mut self, owner: OwnerId, draft: &FactWriteCommand) {
        self.owners.insert(owner);
        let sources = draft.source_id.clone().into_iter();
        self.sources
            .extend(sources.chain(request_source(draft)).map(|id| (owner, id)));
    }
}

/// The source whose ledger rows a write's request key claims.
pub(super) fn request_source(draft: &FactWriteCommand) -> Option<String> {
    let request = draft.request.as_ref()?;
    Some(request.scope().ledger_source())
}

#[derive(Debug)]
pub(crate) struct PreparedMemoryAdmissionNew {
    owner: OwnerId,
    owner_id: Uuid,
    writer: proxiima_core::WriterAttribution,
    draft: FactWriteCommand,
    /// The kind the draft's text names, validated once in preparation.
    kind: PgMemoryKind,
    origins: Vec<Uuid>,
    refs: Vec<Uuid>,
    goal_refs: Vec<Uuid>,
    guided_by: Vec<Uuid>,
    /// The host's read set, checked when the admission materializes.
    reads: BoundReadSet,
    sidecar_tables: Vec<String>,
    /// The one line recall and think show for it.
    sketch: String,
    handle: Uuid,
    handle_origin: HandleOrigin,
    t: Uuid,
    /// The Fact timestamp passed unchanged to the row and outbox, supplied or read from `t`.
    occurred_at: Option<time::OffsetDateTime>,
    expected_head_t: Option<Uuid>,
    /// The version its writer requires to be the head, whatever head
    /// preparation read.
    required_head: Option<Uuid>,
    targets: Vec<Uuid>,
    pub(crate) forked_from: Option<Uuid>,
}

/// One txn: owners upsert + ingest_keys + memory_head + memory.
///
/// `admission.sidecar_tables` is the declared set forget will dump/delete —
/// tables actually inserted for this `t`, never the global registry.
/// `content_id` is the owner-scoped payload (required for A/P).
#[cfg(any(test, feature = "testkit"))]
pub(crate) async fn ingest_fact_timeseries(
    tx: &mut Transaction<'_, Postgres>,
    admission: MemoryAdmissionDraft<'_>,
    content_id: Option<Uuid>,
) -> Result<FactIngestOutcome, StorageError> {
    let blob_id = admission.draft.blob_id;
    let prepared = prepare_fact_memory_admission(
        tx,
        admission,
        None,
        FencesHeld::default(),
        None,
        &[],
        &PROCESS_GLOBAL_UUID_GENERATOR,
    )
    .await?;
    let locked = lock_prepared_memory_admission(tx, prepared).await?;
    let locked = claim_prepared_memory_admission(tx, locked).await?;
    materialize_locked_memory_admission(tx, locked, blob_id, content_id).await
}

/// Process-global UUID generator used by paths that do not inject a test
/// clock-skew generator.
pub(crate) static PROCESS_GLOBAL_UUID_GENERATOR: proxiima_core::MemoryUuidGenerator =
    proxiima_core::MemoryUuidGenerator::process_global();

/// Prepare ordinary Fact admission without touching content, blob, head, or
/// Memory rows. Replay lookup runs first; a new admission arbitrates owner
/// identity, reserves its real identity, and snapshots its lifecycle footprint
/// before locking that footprint. Carries the typed conversation id (when the
/// Fact is `UtteranceV1`), any conversation ids named by new sentences of
/// `DecisionV1`, and the storage handle's memory UUID generator so
/// erased-conversation checks and clock-skew floor enforcement run under the
/// owner fence (`Proxiima.Erased.answers`,
/// `Proxiima.Erased.idOfALaterMessage`). `required_head` is the version the
/// writer requires to be the head of its series; `held` names the fences an
/// earlier admission already committed into this transaction.
pub(crate) async fn prepare_fact_memory_admission(
    tx: &mut Transaction<'_, Postgres>,
    admission: MemoryAdmissionDraft<'_>,
    required_head: Option<MemoryId>,
    held: FencesHeld,
    utterance_conversation_id: Option<&str>,
    decision_conversation_ids: &[&str],
    uuid_generator: &proxiima_core::MemoryUuidGenerator,
) -> Result<PreparedMemoryAdmission, StorageError> {
    prepare_memory_admission_at(
        tx,
        admission,
        PreparationOptions {
            identity: None,
            extra_targets: &[],
            required_head,
            guided_by: &[],
            forked_from: None,
            held,
            utterance_conversation_id,
            decision_conversation_ids,
            uuid_generator,
        },
    )
    .await
}

/// Prepare a derived admission with the version it revises included in the
/// lifecycle set without persisting that version as a pin.
pub(crate) async fn prepare_derived_memory_admission(
    tx: &mut Transaction<'_, Postgres>,
    admission: MemoryAdmissionDraft<'_>,
    supersedes: Option<RevisedVersion>,
    guided_by: &[proxiima_core::GoalId],
) -> Result<PreparedMemoryAdmission, StorageError> {
    let revised = supersedes.map(|revised| revised.memory_id().into_inner());
    prepare_memory_admission_at(
        tx,
        admission,
        PreparationOptions {
            identity: None,
            extra_targets: revised.as_slice(),
            required_head: supersedes.and_then(RevisedVersion::required_head),
            guided_by,
            forked_from: None,
            held: FencesHeld::default(),
            utterance_conversation_id: None,
            decision_conversation_ids: &[],
            uuid_generator: &PROCESS_GLOBAL_UUID_GENERATOR,
        },
    )
    .await
}

/// Insert a lifecycle Fact at an identity already held in the Goal’s lock union.
/// The caller supplies sidecar tables only for the typed Fact it will write.
/// The return time is absent for a replay.
pub(crate) async fn ingest_unpinned_fact_at(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    writer: proxiima_core::WriterAttribution,
    draft: &FactWriteCommand,
    identity: (Uuid, Uuid),
    sidecar_tables: &[String],
) -> Result<(FactIngestOutcome, Option<time::OffsetDateTime>), StorageError> {
    let prepared = prepare_memory_admission_at(
        tx,
        MemoryAdmissionDraft {
            store_number: proxiima_core::memory_store_number(identity.1),
            natural_key: None,
            owner,
            writer,
            draft,
            origins: &[],
            references: &[],
            sidecar_tables,
            // A Goal's lifecycle Facts (write-act, goal change) carry no
            // declared scope.
            scopes: &[],
            payloads: &[],
            // ... and no read set: the engine writes them, not a session.
            reads: &BoundReadSet::default(),
        },
        PreparationOptions {
            identity: Some(identity),
            extra_targets: &[],
            required_head: None,
            guided_by: &[],
            forked_from: None,
            held: FencesHeld::default(),
            utterance_conversation_id: None,
            decision_conversation_ids: &[],
            uuid_generator: &PROCESS_GLOBAL_UUID_GENERATOR,
        },
    )
    .await?;
    let prepared = match claim_prepared_admission(tx, prepared).await? {
        PreparedMemoryAdmission::New(prepared) => prepared,
        PreparedMemoryAdmission::Replay(outcome) => return Ok((outcome, None)),
    };
    let occurred_at = prepared.occurred_at;
    // Reacquiring a Memory handle here would invert the lock order after the Goal lifecycle locks.
    let outcome =
        materialize_prepared_memory_admission_after_locks(tx, prepared, draft.blob_id, None)
            .await?;
    Ok((outcome, occurred_at))
}

/// The probe is the spiice's declaration made executable — `SELECT
/// EXISTS(...)` over the registry table, id column and owner column the
/// [`proxiima_core::ScopeDecl`] names, and nothing storage spelled itself.
/// It runs IN THIS TRANSACTION, under the fence, which is what turns a
/// vanished registry row from a race into a settled refusal.
///
/// # Errors
///
/// [`StorageError::ScopeMissing`] when a scope this write names is no
/// longer registered for `owner`.
async fn fence_declared_scopes(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    scopes: &[ScopeFenceTarget],
) -> Result<(), StorageError> {
    let owner_id = owner.into_inner();
    for scope in scopes {
        crate::access::fences::lock_scope_fence_shared_tx(tx, scope.kind, owner, scope.id).await?;
        let registered: bool = sqlx::query_scalar(scope.probe_sql.clone())
            .bind(owner_id)
            .bind(scope.id)
            .fetch_one(tx.as_mut())
            .await
            .map_err(map_err)?;
        if !registered {
            return Err(StorageError::ScopeMissing {
                kind: scope.kind.as_str().to_owned(),
                id: scope.id,
            });
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct PreparationOptions<'a> {
    pub(crate) identity: Option<(Uuid, Uuid)>,
    pub(crate) extra_targets: &'a [Uuid],
    /// The version that must be the head under its lock.
    pub(crate) required_head: Option<MemoryId>,
    pub(crate) guided_by: &'a [proxiima_core::GoalId],
    pub(crate) forked_from: Option<Uuid>,
    /// The fences an earlier admission already committed into this
    /// transaction; preparation takes only the others.
    pub(crate) held: FencesHeld,
    /// Conversation id when the Fact payload is `UtteranceV1`, read off the
    /// typed payload so erased-conversation checks run without JSON parsing.
    pub(crate) utterance_conversation_id: Option<&'a str>,
    /// Conversation ids named by new sentences of `DecisionV1`, for the
    /// erased-conversation id floor.
    pub(crate) decision_conversation_ids: &'a [&'a str],
    /// Memory UUID generator (process-global in production, clock-shifted in
    /// tests simulating clock skew).
    pub(crate) uuid_generator: &'a proxiima_core::MemoryUuidGenerator,
}

enum AdmissionReplay {
    Replay(FactIngestOutcome),
    Admit,
    Reobserve { next_key: String },
}

async fn decide_admission_replay(
    tx: &mut Transaction<'_, Postgres>,
    admission: MemoryAdmissionDraft<'_>,
    owner: &OwnerId,
    owner_id: Uuid,
    draft: &FactWriteCommand,
    refs: &[Uuid],
    goal_refs: &[Uuid],
) -> Result<AdmissionReplay, StorageError> {
    if let Some(request) = draft.request.as_ref() {
        return Ok(
            match super::request_keys::judge_request(tx, owner, request).await? {
                KeyVerdict::Replay(replay) => AdmissionReplay::Replay(replay.into()),
                KeyVerdict::Fresh => AdmissionReplay::Admit,
            },
        );
    }
    Ok(
        match replay_decision(tx, admission, owner_id, refs, goal_refs).await? {
            ReplayDecision::Replay(replay) => AdmissionReplay::Replay(replay),
            ReplayDecision::Admit => AdmissionReplay::Admit,
            ReplayDecision::Reobserve { next_key } => AdmissionReplay::Reobserve { next_key },
        },
    )
}

/// When the Fact of `draft`, admitted at `t`, happened: the instant it names,
/// or else its admission (`Proxiima.Memory.occurrenceSource`).
pub(super) fn fact_occurrence(draft: &FactWriteCommand, t: Uuid) -> time::OffsetDateTime {
    draft
        .occurred_at
        .unwrap_or_else(|| MemoryId::new(t).created_at())
}

async fn inherited_fork_source(
    tx: &mut Transaction<'_, Postgres>,
    source: Option<Uuid>,
    prior: Option<Uuid>,
) -> Result<Option<Uuid>, StorageError> {
    Ok(if let Some(anchor) = source {
        Some(anchor)
    } else if let Some(head) = prior {
        sqlx::query_scalar(
            "SELECT forked_from FROM proxiima_core.memory_including_forgotten WHERE t = $1",
        )
        .bind(head)
        .fetch_optional(tx.as_mut())
        .await
        .map_err(map_err)?
        .flatten()
    } else {
        None
    })
}

pub(crate) async fn prepare_memory_admission_at(
    tx: &mut Transaction<'_, Postgres>,
    admission: MemoryAdmissionDraft<'_>,
    options: PreparationOptions<'_>,
) -> Result<PreparedMemoryAdmission, StorageError> {
    let MemoryAdmissionDraft { owner, draft, .. } = admission;
    let owner_id = owner.into_inner();

    let kind = validated_admission_kind(draft)?;
    let pins = classify_admission_pins(kind, admission, options.guided_by)?;
    let reobservation_key = match decide_admission_replay(
        tx,
        admission,
        owner,
        owner_id,
        draft,
        &pins.refs,
        &pins.goal_refs,
    )
    .await?
    {
        AdmissionReplay::Replay(replay) => return Ok(PreparedMemoryAdmission::Replay(replay)),
        AdmissionReplay::Admit => None,
        AdmissionReplay::Reobserve { next_key } => Some(next_key),
    };

    take_admission_fences(tx, admission, options.held).await?;

    // Read erased keys and the erased-conversation row ONLY after taking the
    // owner's shared fence, so a write that waited behind the yes or erase
    // observes the committed row (`Proxiima.Erased.answers`,
    // `Proxiima.Erased.idOfALaterMessage`).
    let erased_until_t = super::erased_conversations::check_utterance_admission(
        tx,
        owner_id,
        draft,
        options.utterance_conversation_id,
    )
    .await?;
    let decision_erased_until_t =
        super::erased_conversations::erased_conversation_floor_for_decision(
            tx,
            owner_id,
            options.decision_conversation_ids,
        )
        .await?;

    let (handle, handle_origin) =
        admission_handle(tx, admission, options.identity, options.uuid_generator).await?;
    let expected_head_t = expected_series_head(tx, handle, handle_origin).await?;
    // `Causa.ForkAnchorAligned`.
    // The anchor is provenance, not a new edge kind, and is copied only from
    // the series head already held by this admission's owner fence.
    let inherited_fork_anchor =
        inherited_fork_source(tx, options.forked_from, expected_head_t).await?;
    let floor = expected_head_t
        .into_iter()
        .chain(erased_until_t)
        .chain(decision_erased_until_t)
        .max();
    let t = mint_admission_t(
        admission.store_number,
        options.identity,
        floor,
        options.uuid_generator,
    )?;
    #[cfg(test)]
    crate::pause_point::reach(crate::pause_point::AFTER_SERIES_MINT, handle).await;
    let occurred_at = (kind == PgMemoryKind::Fact).then(|| fact_occurrence(draft, t));

    let targets = pins.targets(
        t,
        expected_head_t,
        inherited_fork_anchor,
        options.extra_targets,
        admission.reads,
    );
    let sketch = super::sketch::sketch_line(
        kind.into(),
        draft.rendered_text.as_deref(),
        admission.payloads,
    );
    let mut draft = draft.clone();
    if reobservation_key.is_some() {
        draft.ingest_key = reobservation_key;
    }
    Ok(PreparedMemoryAdmission::New(Box::new(
        PreparedMemoryAdmissionNew {
            owner: *owner,
            owner_id,
            writer: admission.writer,
            draft,
            kind,
            origins: pins.origins,
            refs: pins.refs,
            goal_refs: pins.goal_refs,
            guided_by: pins.guided_by,
            reads: admission.reads.clone(),
            sidecar_tables: admission.sidecar_tables.to_vec(),
            sketch,
            handle,
            handle_origin,
            t,
            occurred_at,
            expected_head_t,
            required_head: options.required_head.map(MemoryId::into_inner),
            targets,
            forked_from: inherited_fork_anchor,
        },
    )))
}

struct AdmissionPins {
    origins: Vec<Uuid>,
    refs: Vec<Uuid>,
    goal_refs: Vec<Uuid>,
    guided_by: Vec<Uuid>,
}

impl AdmissionPins {
    fn targets(
        &self,
        t: Uuid,
        expected_head_t: Option<Uuid>,
        forked_from: Option<Uuid>,
        extra_targets: &[Uuid],
        reads: &BoundReadSet,
    ) -> Vec<Uuid> {
        std::iter::once(t)
            .chain(expected_head_t)
            .chain(self.origins.iter().copied())
            .chain(self.refs.iter().copied())
            .chain(self.goal_refs.iter().copied())
            .chain(extra_targets.iter().copied())
            .chain(forked_from)
            .chain(self.guided_by.iter().copied())
            .chain(reads.reads().local().map(|(id, _)| id.into_inner()))
            .collect()
    }
}

fn classify_admission_pins(
    kind: PgMemoryKind,
    admission: MemoryAdmissionDraft<'_>,
    guided_by: &[proxiima_core::GoalId],
) -> Result<AdmissionPins, StorageError> {
    let mut origins = pin_memory_ids(admission.origins)?;
    let (mut refs, goal_refs) = pin_reference_ids(admission.references);
    // `Causa.principle_1_fact_has_no_origins`. Classify Fact evidence and prior requests as references.
    if kind == PgMemoryKind::Fact {
        for id in origins.drain(..) {
            if !refs.contains(&id) {
                refs.push(id);
            }
        }
    }
    Ok(AdmissionPins {
        origins,
        refs,
        goal_refs,
        guided_by: guided_by.iter().map(|id| id.into_inner()).collect(),
    })
}

pub(super) fn mint_admission_t(
    store_number: u16,
    identity: Option<(Uuid, Uuid)>,
    floor: Option<Uuid>,
    uuid_generator: &proxiima_core::MemoryUuidGenerator,
) -> Result<Uuid, StorageError> {
    if let Some((_, t)) = identity {
        Ok(t)
    } else if let Some(floor) = floor {
        uuid_generator
            .new_uuid_after(store_number, floor)
            .ok_or_else(|| {
                StorageError::ConstraintViolation("memory UUID timestamp range exhausted".into())
            })
    } else {
        Ok(uuid_generator.new_uuid(store_number))
    }
}

/// Take the fences and the `owners` row of a new admission, except those
/// `held` names as already this transaction's.
async fn take_admission_fences(
    tx: &mut Transaction<'_, Postgres>,
    admission: MemoryAdmissionDraft<'_>,
    held: FencesHeld,
) -> Result<(), StorageError> {
    let source = admission.draft.source_id.clone();
    // The request key's claim needs its ledger's fence too, and every lock an
    // admission takes later comes after the fences.
    let sources = [
        source.filter(|_| !held.source),
        request_source(admission.draft).filter(|_| !held.request),
    ];
    let sources = sources.into_iter().flatten().collect();
    take_write_fences(tx, admission.owner, held.owner, sources, admission.scopes).await
}

/// Take `owner`'s fence, unless this transaction holds it, then the fences of
/// `sources` and `scopes`, and ensure the `owners` row.
pub(super) async fn take_write_fences(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    owner_held: bool,
    sources: std::collections::BTreeSet<String>,
    scopes: &[ScopeFenceTarget],
) -> Result<(), StorageError> {
    // A new admission takes the owner fence BEFORE arbitrating the owner row.
    // This is the absent-owner half of the transfer order: a transfer may
    // already hold the destination fence while it creates that row, so an
    // append must wait on the fence rather than insert the row and then wait
    // behind its own uncommitted owner row.
    // A fence an earlier admission of this transaction holds is held until
    // commit, and so is the `owners` row it ensured.
    if !owner_held {
        crate::access::fences::lock_owner_fence_shared_tx(tx, owner).await?;
    }
    let sources: Vec<String> = sources.into_iter().collect();
    crate::access::fences::lock_source_fences_shared_tx(tx, owner, &sources).await?;
    // `Proxiima.Payloads.scopeAdmissionOrder` avoids a lock cycle with scope erase.
    fence_declared_scopes(tx, owner, scopes).await?;
    if !owner_held {
        crate::access::owner_registry::ensure_owner_row(tx.as_mut(), owner).await?;
    }
    // These fences are held through commit, so a whole-owner/source erase
    // either waits for this write or observes it in the exact-scope
    // revalidation before deleting anything.
    Ok(())
}

/// The series head this admission must find under its locks: none for a
/// handle it minted, which no other transaction can name.
async fn expected_series_head(
    tx: &mut Transaction<'_, Postgres>,
    handle: Uuid,
    origin: HandleOrigin,
) -> Result<Option<Uuid>, StorageError> {
    // Read before minting so a version that cannot become head cannot take the higher publication position.
    Ok(match origin {
        HandleOrigin::Minted => None,
        HandleOrigin::NewSeries | HandleOrigin::Named => {
            sqlx::query_scalar("SELECT t FROM proxiima_core.memory_head WHERE handle = $1")
                .bind(handle)
                .fetch_optional(tx.as_mut())
                .await
                .map_err(map_err)?
        }
    })
}

/// Only Facts can carry a source and ingest key together or an explicit occurrence time.
fn validated_admission_kind(draft: &FactWriteCommand) -> Result<PgMemoryKind, StorageError> {
    if draft.source_id.is_some() != draft.ingest_key.is_some() {
        return Err(StorageError::ConstraintViolation(
            "source_id and ingest_key must both be set or both be absent".into(),
        ));
    }
    let kind = PgMemoryKind::from(draft.kind);
    let is_fact = kind == PgMemoryKind::Fact;
    if !is_fact && (draft.source_id.is_some() || draft.ingest_key.is_some()) {
        return Err(StorageError::ConstraintViolation(
            "A/P cannot carry source_id/ingest_key".into(),
        ));
    }
    if !is_fact && draft.occurred_at.is_some() {
        return Err(StorageError::ConstraintViolation(
            "A/P cannot carry occurred_at".into(),
        ));
    }
    Ok(kind)
}

async fn admission_handle(
    tx: &mut Transaction<'_, Postgres>,
    admission: MemoryAdmissionDraft<'_>,
    reserved: Option<(Uuid, Uuid)>,
    uuid_generator: &proxiima_core::MemoryUuidGenerator,
) -> Result<(Uuid, HandleOrigin), StorageError> {
    // `Proxiima.Admission.factSeries`.
    if let Some((handle, _)) = reserved {
        return Ok((handle, HandleOrigin::NewSeries));
    }
    if let Some(handle) = admission.draft.handle {
        return Ok((handle, HandleOrigin::Named));
    }
    if let Some(key) = admission.natural_key
        && let Some(handle) =
            resolve_natural_series_handle(tx, admission.owner, &admission.draft.schema_id, key)
                .await?
    {
        return Ok((handle, HandleOrigin::Named));
    }
    Ok((
        uuid_generator.new_uuid(admission.store_number),
        HandleOrigin::Minted,
    ))
}

/// Runs after owner/source/scope fences and before handle/lifecycle locks.
async fn resolve_natural_series_handle(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    schema_id: &proxiima_core::SchemaId,
    key: &MemoryNaturalKey,
) -> Result<Option<Uuid>, StorageError> {
    let columns = key.snapshot.columns();
    let lock = natural_key_lock(owner, schema_id, key, columns);
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(lock)
        .execute(tx.as_mut())
        .await
        .map_err(map_err)?;
    let columns = columns
        .iter()
        .map(|(name, value)| (name.as_str(), value.clone()))
        .collect::<Vec<_>>();
    // `Proxiima.Admission.reuseNaturalSeries`: lifecycle scope exposes forgotten heads.
    let lifecycle = crate::lifecycle_scope::PgLifecycleScope::enter(tx.as_mut()).await?;
    let handle = super::query::owned_head_handle(
        tx.as_mut(),
        *owner,
        schema_id,
        &key.sidecar_table,
        &key.memory_key_column,
        &columns,
    )
    .await;
    lifecycle.finish(tx.as_mut(), handle).await
}

/// Stable, domain-separated lock key only; never a stored memory or series ID.
fn natural_key_lock(
    owner: &OwnerId,
    schema_id: &proxiima_core::SchemaId,
    key: &MemoryNaturalKey,
    columns: &[(String, SidecarAtom)],
) -> i64 {
    fn part(hash: &mut blake3::Hasher, bytes: &[u8]) {
        hash.update(&(bytes.len() as u64).to_be_bytes());
        hash.update(bytes);
    }
    let mut hash = blake3::Hasher::new();
    part(&mut hash, b"proxiima-natural-series-lock-v1");
    part(&mut hash, owner.into_inner().as_bytes());
    part(&mut hash, schema_id.as_str().as_bytes());
    part(&mut hash, key.sidecar_table.as_bytes());
    part(&mut hash, key.memory_key_column.as_bytes());
    for (column, atom) in columns {
        part(&mut hash, column.as_bytes());
        match atom {
            SidecarAtom::Uuid(value) => {
                part(&mut hash, b"uuid");
                part(&mut hash, value.as_bytes());
            }
            SidecarAtom::Text(value) => {
                part(&mut hash, b"text");
                part(&mut hash, value.as_bytes());
            }
            SidecarAtom::Bool(value) => {
                part(&mut hash, b"bool");
                part(&mut hash, &[u8::from(*value)]);
            }
            SidecarAtom::I32(value) => {
                part(&mut hash, b"integer");
                part(&mut hash, &i64::from(*value).to_be_bytes());
            }
            SidecarAtom::I64(value) => {
                part(&mut hash, b"integer");
                part(&mut hash, &value.to_be_bytes());
            }
        }
    }
    let digest = hash.finalize();
    let mut bytes = [0; 8];
    bytes.copy_from_slice(&digest.as_bytes()[..8]);
    i64::from_be_bytes(bytes)
}

async fn load_ingest_replay(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    source_id: &str,
    key: &str,
    refs: &[Uuid],
    goal_refs: &[Uuid],
) -> Result<Option<FactIngestOutcome>, StorageError> {
    let Some(replay_t): Option<Uuid> = sqlx::query_scalar(
        "SELECT t FROM proxiima_core.ingest_keys
          WHERE owner_id = $1 AND source_id = $2 AND ingest_key = $3",
    )
    .bind(owner_id)
    .bind(source_id)
    .bind(key)
    .fetch_optional(tx.as_mut())
    .await
    .map_err(map_err)?
    else {
        return Ok(None);
    };
    // Missing refs refuse replay because an empty default could bless a changed declaration.
    let lifecycle = crate::lifecycle_scope::PgLifecycleScope::enter(tx.as_mut()).await?;
    let replay_row: Result<Option<ReplayRow>, StorageError> = sqlx::query_as(
        "SELECT handle, refs, goal_refs, forgotten_at IS NOT NULL, blob_id
           FROM proxiima_core.memory_including_forgotten WHERE t = $1 AND owner_id = $2",
    )
    .bind(replay_t)
    .bind(owner_id)
    .fetch_optional(tx.as_mut())
    .await
    .map_err(map_err);
    let replay_row = lifecycle
        .finish(tx.as_mut(), replay_row)
        .await?
        .ok_or_else(|| internal(format!("ingest key claims t {replay_t} with no memory row")))?;
    let (Some(stored_refs), Some(stored_goal_refs)) = (replay_row.1, replay_row.2) else {
        return Err(StorageError::Conflict(
            "fact replay references are unavailable for this admission".into(),
        ));
    };
    if stored_refs != refs || stored_goal_refs != goal_refs {
        return Err(StorageError::ReplayChanged(ReplayDrift::FactRefs));
    }
    Ok(Some(FactIngestOutcome {
        receipt_id: None,
        memory_id: MemoryId::new(replay_t),
        idempotent_replay: true,
        cited_object_id: replay_row.4,
        handle: replay_row.0,
        forgotten: replay_row.3,
        displaced: None,
    }))
}

/// `(handle, refs, goal_refs, forgotten, cited object)` of a replayed
/// admission; a forgotten one's citation is still its own.
type ReplayRow = (
    Uuid,
    Option<Vec<Uuid>>,
    Option<Vec<Uuid>>,
    bool,
    Option<Uuid>,
);

/// What a sourced admission's replay key resolves to, before any fence.
#[derive(Debug)]
enum ReplayDecision {
    /// Unsourced, or a key nothing has claimed: admit.
    Admit,
    /// The key's admission — or, for a re-observing write, its newest
    /// re-observation — still stands: replay it.
    Replay(FactIngestOutcome),
    /// A re-observing write whose newest admission a later one displaced:
    /// admit it again under `next_key`.
    Reobserve { next_key: String },
}

/// The replay key a sourced admission arrived under, with the pins a replay
/// must match.
#[derive(Debug, Clone, Copy)]
pub(super) struct IngestReceipt<'a> {
    pub(super) owner_id: Uuid,
    pub(super) source_id: &'a str,
    pub(super) key: &'a str,
    pub(super) refs: &'a [Uuid],
    pub(super) goal_refs: &'a [Uuid],
}

async fn replay_decision(
    tx: &mut Transaction<'_, Postgres>,
    admission: MemoryAdmissionDraft<'_>,
    owner_id: Uuid,
    refs: &[Uuid],
    goal_refs: &[Uuid],
) -> Result<ReplayDecision, StorageError> {
    let (Some(source_id), Some(key)) = (
        admission.draft.source_id.as_deref(),
        admission.draft.ingest_key.as_deref(),
    ) else {
        return Ok(ReplayDecision::Admit);
    };
    let Some(replay) = load_ingest_replay(tx, owner_id, source_id, key, refs, goal_refs).await?
    else {
        return Ok(ReplayDecision::Admit);
    };
    if !admission
        .natural_key
        .is_some_and(|natural| natural.reobserve_displaced)
    {
        return Ok(ReplayDecision::Replay(replay));
    }
    let receipt = IngestReceipt {
        owner_id,
        source_id,
        key,
        refs,
        goal_refs,
    };
    latest_observation(tx, receipt, replay).await
}

/// Follow a replayed key's re-observations to the newest admission of the
/// payload, and decide between replaying it and admitting it again.
async fn latest_observation(
    tx: &mut Transaction<'_, Postgres>,
    receipt: IngestReceipt<'_>,
    replay: FactIngestOutcome,
) -> Result<ReplayDecision, StorageError> {
    let mut latest = replay;
    let mut n: u64 = 1;
    loop {
        let next_key = reobservation_key(receipt.key, n);
        if let Some(outcome) = load_ingest_replay(
            tx,
            receipt.owner_id,
            receipt.source_id,
            &next_key,
            receipt.refs,
            receipt.goal_refs,
        )
        .await?
        {
            latest = outcome;
            n += 1;
            continue;
        }
        let displaced: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1
                   FROM proxiima_core.memory_head h
                   JOIN proxiima_core.live_memory m
                     ON m.t = $2 AND m.owner_id = $3
                  WHERE h.handle = $1 AND h.t <> $2
             )",
        )
        .bind(latest.handle)
        .bind(latest.memory_id.into_inner())
        .bind(receipt.owner_id)
        .fetch_one(tx.as_mut())
        .await
        .map_err(map_err)?;
        // `Proxiima.Admission.appendObservation`.
        return Ok(if displaced {
            ReplayDecision::Reobserve { next_key }
        } else {
            ReplayDecision::Replay(latest)
        });
    }
}

/// The replay key of re-observation `n` of `key`: domain-separated from the
/// source's own keys, and as opaque as the key it extends (docs/concepts.md
/// §Idempotency-key constraint).
fn reobservation_key(key: &str, n: u64) -> String {
    let mut hash = blake3::Hasher::new();
    hash.update(b"proxiima-reobservation-v1");
    hash.update(&(key.len() as u64).to_be_bytes());
    hash.update(key.as_bytes());
    hash.update(&n.to_be_bytes());
    hash.finalize().to_hex().to_string()
}

/// Claim the request ledger (when present) and the sourced replay key after
/// the lifecycle set is held. A concurrent loser discovers the replay here,
/// still before citation/content persistence. The locks and the validated
/// head stay held either way.
///
/// `Proxiima.Admission.replayAuthority` keeps a revision's natural note key
/// from returning the older version.
pub(crate) async fn claim_prepared_memory_admission(
    tx: &mut Transaction<'_, Postgres>,
    locked: LockedPreparedMemoryAdmission,
) -> Result<LockedPreparedMemoryAdmission, StorageError> {
    let LockedPreparedMemoryAdmission::New(locked) = locked else {
        return Ok(locked);
    };
    Ok(match claim_replay(tx, &locked.0).await? {
        Some(replay) => LockedPreparedMemoryAdmission::Replay(replay),
        None => LockedPreparedMemoryAdmission::New(locked),
    })
}

/// [`claim_prepared_memory_admission`] for a caller that holds the lock union
/// itself and materializes through
/// [`materialize_prepared_memory_admission_after_locks`].
async fn claim_prepared_admission(
    tx: &mut Transaction<'_, Postgres>,
    prepared: PreparedMemoryAdmission,
) -> Result<PreparedMemoryAdmission, StorageError> {
    let PreparedMemoryAdmission::New(prepared) = prepared else {
        return Ok(prepared);
    };
    Ok(match claim_replay(tx, &prepared).await? {
        Some(replay) => PreparedMemoryAdmission::Replay(replay),
        None => PreparedMemoryAdmission::New(prepared),
    })
}

/// The replay a claim discovers, or `None` when this admission claimed its
/// keys.
async fn claim_replay(
    tx: &mut Transaction<'_, Postgres>,
    prepared: &PreparedMemoryAdmissionNew,
) -> Result<Option<FactIngestOutcome>, StorageError> {
    if let Some(request) = prepared.draft.request.as_ref() {
        return Ok(
            match super::request_keys::claim_request(tx, &prepared.owner, request, prepared.t)
                .await?
            {
                KeyVerdict::Fresh => None,
                KeyVerdict::Replay(replay) => Some(replay.into()),
            },
        );
    }
    let (Some(source_id), Some(key)) = (
        prepared.draft.source_id.as_deref(),
        prepared.draft.ingest_key.as_deref(),
    ) else {
        return Ok(None);
    };
    let receipt = IngestReceipt {
        owner_id: prepared.owner_id,
        source_id,
        key,
        refs: &prepared.refs,
        goal_refs: &prepared.goal_refs,
    };
    claim_receipt(tx, receipt, prepared.t).await
}

/// Claim a sourced replay key for `t`: `None` when it was free, else the
/// replay of the admission that holds it.
pub(super) async fn claim_receipt(
    tx: &mut Transaction<'_, Postgres>,
    receipt: IngestReceipt<'_>,
    t: Uuid,
) -> Result<Option<FactIngestOutcome>, StorageError> {
    let claimed = sqlx::query(
        "INSERT INTO proxiima_core.ingest_keys (owner_id, source_id, ingest_key, t)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (owner_id, source_id, ingest_key) DO NOTHING",
    )
    .bind(receipt.owner_id)
    .bind(receipt.source_id)
    .bind(receipt.key)
    .bind(t)
    .execute(tx.as_mut())
    .await
    .map_err(map_err)?;
    if claimed.rows_affected() != 0 {
        return Ok(None);
    }
    load_ingest_replay(
        tx,
        receipt.owner_id,
        receipt.source_id,
        receipt.key,
        receipt.refs,
        receipt.goal_refs,
    )
    .await?
    .ok_or_else(|| internal("ingest key conflict had no replay row".to_owned()))
    .map(Some)
}

/// Take a prepared admission's remaining locks once, validate its series
/// head under them once, and answer the witness that both happened.
pub(crate) async fn lock_prepared_memory_admission(
    tx: &mut Transaction<'_, Postgres>,
    prepared: PreparedMemoryAdmission,
) -> Result<LockedPreparedMemoryAdmission, StorageError> {
    let prepared = match prepared {
        PreparedMemoryAdmission::New(prepared) => prepared,
        PreparedMemoryAdmission::Replay(outcome) => {
            return Ok(LockedPreparedMemoryAdmission::Replay(outcome));
        }
    };
    lock_prepared_memory_targets(tx, &prepared).await?;
    if let Some(replay) = validate_prepared_memory_head(tx, &prepared).await? {
        return Ok(LockedPreparedMemoryAdmission::Replay(replay));
    }
    Ok(LockedPreparedMemoryAdmission::New(LockedMemoryAdmission(
        prepared,
    )))
}

/// The handle lock, then the sorted lifecycle set. Preparation already took
/// the owner, source and scope fences in this transaction, and a
/// [`PreparedMemoryAdmissionNew`] comes only from preparation, so they are
/// not taken again here.
///
/// A handle this admission minted needs no handle lock: no other transaction
/// can name it. A Fact whose only target is its own fresh `t` takes no
/// lifecycle lock here either: `memory_pin_checks` takes the version lock of
/// `NEW.t` before the row is visible, which is all a row with no pin needs.
/// Split from [`validate_prepared_memory_head`] so a caller that already owns
/// these locks can still run the validation.
async fn lock_prepared_memory_targets(
    tx: &mut Transaction<'_, Postgres>,
    prepared: &PreparedMemoryAdmissionNew,
) -> Result<(), StorageError> {
    // `Proxiima.Admission.memoryLockOrder`.
    if prepared.handle_origin != HandleOrigin::Minted {
        crate::verbs::forget::lock_memory_handles_tx(tx, &[prepared.handle]).await?;
    }
    let unpinned_fact =
        prepared.kind == PgMemoryKind::Fact && prepared.targets.as_slice() == [prepared.t];
    if unpinned_fact {
        return Ok(());
    }
    crate::verbs::forget::lock_lifecycle_targets_tx(tx, &prepared.targets).await
}

/// What a revision does once its series head is locked, with the replay its
/// request key already names.
#[derive(Debug, PartialEq, Eq)]
enum RevisionAction<R> {
    ReplayStoredVersion(R),
    RefuseMovedHead { named: Uuid },
    AppendVersion,
}

/// `Proxiima.Memory.revisionAction`. A committed key answers first
/// (`Proxiima.Memory.a_committed_key_replays`), and a write that names no
/// `required_head` is never refused here
/// (`Proxiima.Memory.only_a_required_head_refuses`).
fn revision_action<R>(
    committed: Option<R>,
    required_head: Option<Uuid>,
    head: Option<Uuid>,
) -> RevisionAction<R> {
    match (committed, required_head) {
        (Some(replay), _) => RevisionAction::ReplayStoredVersion(replay),
        (None, Some(named)) if head != Some(named) => RevisionAction::RefuseMovedHead { named },
        (None, _) => RevisionAction::AppendVersion,
    }
}

/// Also used by materialization callers that acquire the locks themselves.
/// Answers the replay a write that requires the head found for its request
/// key: the first try of a repeated request may have committed while this one
/// waited for the lock.
/// A minted handle has no head another transaction could have moved.
async fn validate_prepared_memory_head(
    tx: &mut Transaction<'_, Postgres>,
    prepared: &PreparedMemoryAdmissionNew,
) -> Result<Option<FactIngestOutcome>, StorageError> {
    if prepared.handle_origin == HandleOrigin::Minted && prepared.required_head.is_none() {
        return Ok(None);
    }
    let locked: Option<(Uuid, bool)> = sqlx::query_as(
        "SELECT h.t, m.t IS NOT NULL
           FROM proxiima_core.memory_head h
           LEFT JOIN proxiima_core.memory_including_forgotten m
             ON m.t = h.t AND m.owner_id = $2 AND m.forgotten_at IS NULL
          WHERE h.handle = $1 FOR UPDATE OF h",
    )
    .bind(prepared.handle)
    .bind(prepared.owner_id)
    .fetch_optional(tx.as_mut())
    .await
    .map_err(map_err)?;
    let current_head = locked.map(|(head, _)| head);
    // A head that was moved to another owner or forgotten since the writer
    // read it is none to revise.
    let standing_head = locked.and_then(|(head, stands)| stands.then_some(head));
    // The version the writer named comes before the head preparation read: a
    // retry cannot make it the head again.
    let committed = match (prepared.required_head, prepared.draft.request.as_ref()) {
        (Some(_), Some(request)) => {
            match super::request_keys::judge_request(tx, &prepared.owner, request).await? {
                KeyVerdict::Replay(replay) => Some(replay),
                KeyVerdict::Fresh => None,
            }
        }
        _ => None,
    };
    match revision_action(committed, prepared.required_head, standing_head) {
        RevisionAction::ReplayStoredVersion(replay) => return Ok(Some(replay.into())),
        RevisionAction::RefuseMovedHead { named } => {
            return Err(match standing_head {
                Some(head) => StorageError::HeadMoved {
                    named: MemoryId::new(named),
                    head: MemoryId::new(head),
                },
                None => StorageError::NotFound,
            });
        }
        RevisionAction::AppendVersion => {}
    }
    // Retry if the locked head moved since reservation so a stale version is never materialized.
    if current_head != prepared.expected_head_t {
        return Err(StorageError::Retryable(
            "memory series head changed while preparing admission".into(),
        ));
    }
    Ok(None)
}

/// Materialize an admission [`lock_prepared_memory_admission`] locked and
/// validated: no lock is taken and no head read again.
pub(crate) async fn materialize_locked_memory_admission(
    tx: &mut Transaction<'_, Postgres>,
    locked: LockedPreparedMemoryAdmission,
    blob_id: Option<Uuid>,
    content_id: Option<Uuid>,
) -> Result<FactIngestOutcome, StorageError> {
    match locked {
        LockedPreparedMemoryAdmission::New(locked) => {
            materialize_validated(tx, locked.0, blob_id, content_id).await
        }
        LockedPreparedMemoryAdmission::Replay(outcome) => Ok(outcome),
    }
}

/// Materialize under the caller’s lock union and still validate the head here.
pub(crate) async fn materialize_prepared_memory_admission_after_locks(
    tx: &mut Transaction<'_, Postgres>,
    prepared: Box<PreparedMemoryAdmissionNew>,
    blob_id: Option<Uuid>,
    content_id: Option<Uuid>,
) -> Result<FactIngestOutcome, StorageError> {
    if let Some(replay) = validate_prepared_memory_head(tx, &prepared).await? {
        return Ok(replay);
    }
    materialize_validated(tx, prepared, blob_id, content_id).await
}

async fn materialize_validated(
    tx: &mut Transaction<'_, Postgres>,
    mut prepared: Box<PreparedMemoryAdmissionNew>,
    blob_id: Option<Uuid>,
    content_id: Option<Uuid>,
) -> Result<FactIngestOutcome, StorageError> {
    if blob_id.is_some() {
        prepared.draft.blob_id = blob_id;
    }
    let reads = validate_read_set(tx, &prepared.reads).await?;
    let read_pins = stored_local_reads(
        reads.local,
        &[
            &prepared.origins,
            &prepared.refs,
            &prepared.goal_refs,
            &prepared.guided_by,
            prepared.forked_from.as_slice(),
        ],
    );
    let content_id = resolve_admission_content_id(tx, &prepared, content_id).await?;
    let shared = SharedColumns {
        owner_id: prepared.owner_id,
        writer: prepared.writer,
        kind: prepared.kind,
        schema_id: prepared.draft.schema_id.as_str(),
        origins: &prepared.origins,
        refs: &prepared.refs,
        goal_refs: &prepared.goal_refs,
        guided_by: &prepared.guided_by,
        sidecar_tables: &prepared.sidecar_tables,
        forked_from: prepared.forked_from,
        read_pins: &read_pins,
    };
    let version = NewVersion {
        handle: prepared.handle,
        t: prepared.t,
        source_id: prepared.draft.source_id.as_deref(),
        ingest_key: prepared.draft.ingest_key.as_deref(),
        blob_id: prepared.draft.blob_id,
        content_id,
        occurred_at: prepared.occurred_at,
        lexical_language: prepared.draft.lexical_language.as_deref(),
        sketch: &prepared.sketch,
    };
    if prepared.handle_origin.starts_series() {
        start_series(tx, shared, &[version]).await?;
    } else {
        advance_series(tx, &prepared).await?;
    }
    insert_versions(tx, shared, &[version], &reads.other_store).await?;
    Ok(FactIngestOutcome {
        receipt_id: None,
        memory_id: MemoryId::new(prepared.t),
        idempotent_replay: false,
        cited_object_id: prepared.draft.blob_id,
        handle: prepared.handle,
        forgotten: false,
        displaced: prepared.expected_head_t.map(MemoryId::new),
    })
}

/// Keep local reads in observation order under `Proxiima.Edges.keepReadPin`.
fn stored_local_reads(reads: Vec<Uuid>, stronger: &[&[Uuid]]) -> Vec<Uuid> {
    reads
        .into_iter()
        .filter(|id| !stronger.iter().any(|pins| pins.contains(id)))
        .collect()
}

pub(super) struct ValidatedReads {
    pub(super) local: Vec<Uuid>,
    pub(super) other_store: Vec<Uuid>,
}

/// Resolve local pins under the bound reader's scope in the write transaction,
/// after the lifecycle locks have been taken. An unavailable local pin
/// refuses a strict write and is omitted on replay (`Proxiima.Edges.admitLocalRead`,
/// `Proxiima.Edges.only_a_replayed_read_is_omitted`).
/// Other-store pins still require evidence from the other-stores port.
pub(super) async fn validate_read_set(
    tx: &mut Transaction<'_, Postgres>,
    bound: &BoundReadSet,
) -> Result<ValidatedReads, StorageError> {
    use proxiima_core::ReadSetPolicy;

    let other_store = bound
        .other_store_reads()
        .map_err(|memory| StorageError::UnreadableRead { memory })?;
    let local = bound.reads().local();
    let ids: Vec<Uuid> = local.map(|(id, _)| id.into_inner()).collect();
    if ids.is_empty() {
        return Ok(ValidatedReads {
            local: ids,
            other_store,
        });
    }
    let readable =
        crate::owner_scope::live_memory_owners_as(tx.as_mut(), bound.reader(), &ids).await?;
    let readable: std::collections::HashMap<Uuid, Uuid> = readable.into_iter().collect();
    let mut local = Vec::with_capacity(ids.len());
    for (memory, space) in bound.reads().local() {
        if readable.get(&memory.into_inner()) == Some(&space.into_inner()) {
            local.push(memory.into_inner());
        } else {
            match bound.policy() {
                ReadSetPolicy::Strict => return Err(StorageError::UnreadableRead { memory }),
                ReadSetPolicy::Replay => {}
            }
        }
    }
    Ok(ValidatedReads { local, other_store })
}

/// Record the other-store reads of fresh rows in `memory_external_origin`
/// with kind `read`. An origin or reference this write records for the same
/// memory afterwards replaces the row ([`super::derive_append::record_external_edges`]).
async fn record_other_store_reads(
    tx: &mut Transaction<'_, Postgres>,
    ts: &[Uuid],
    reads: &[Uuid],
) -> Result<(), StorageError> {
    if reads.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO proxiima_core.memory_external_origin (t, memory, edge_kind)
         SELECT t, memory, $3 FROM unnest($1::uuid[]) AS t CROSS JOIN unnest($2::uuid[]) AS memory
         ON CONFLICT DO NOTHING",
    )
    .bind(ts)
    .bind(reads)
    .bind(proxiima_core::EdgeKind::Read.as_str())
    .execute(tx.as_mut())
    .await
    .map_err(map_err)?;
    Ok(())
}

/// The owner-scoped content row this admission stores, materializing one from
/// the draft payload when the caller did not already resolve it. Facts carry
/// their payload inline and need none.
async fn resolve_admission_content_id(
    tx: &mut Transaction<'_, Postgres>,
    prepared: &PreparedMemoryAdmissionNew,
    content_id: Option<Uuid>,
) -> Result<Option<Uuid>, StorageError> {
    if let Some(id) = content_id {
        return Ok(Some(id));
    }
    if prepared.kind == PgMemoryKind::Fact {
        return Ok(None);
    }
    let draft = &prepared.draft;
    let text = draft
        .rendered_text
        .as_deref()
        .map_or(draft.payload.as_slice(), str::as_bytes);
    Ok(Some(
        super::content::ensure_text_content(
            tx,
            prepared.owner_id,
            prepared.kind.label(),
            draft.schema_id.as_str(),
            text,
        )
        .await?,
    ))
}

/// What the new versions of one write have in common.
#[derive(Debug, Clone, Copy)]
pub(super) struct SharedColumns<'a> {
    pub(super) owner_id: Uuid,
    pub(super) writer: proxiima_core::WriterAttribution,
    pub(super) kind: PgMemoryKind,
    pub(super) schema_id: &'a str,
    pub(super) origins: &'a [Uuid],
    pub(super) refs: &'a [Uuid],
    pub(super) goal_refs: &'a [Uuid],
    pub(super) guided_by: &'a [Uuid],
    pub(super) sidecar_tables: &'a [String],
    pub(super) forked_from: Option<Uuid>,
    pub(super) read_pins: &'a [Uuid],
}

/// One new version of a write, beside its [`SharedColumns`].
#[derive(Debug, Clone, Copy)]
pub(super) struct NewVersion<'a> {
    pub(super) handle: Uuid,
    pub(super) t: Uuid,
    pub(super) source_id: Option<&'a str>,
    pub(super) ingest_key: Option<&'a str>,
    pub(super) blob_id: Option<Uuid>,
    pub(super) content_id: Option<Uuid>,
    pub(super) occurred_at: Option<time::OffsetDateTime>,
    pub(super) lexical_language: Option<&'a str>,
    /// The one line recall and think show for it.
    pub(super) sketch: &'a str,
}

/// Open the series of `versions`, each at its first version. A handle that is
/// already a series is refused by `memory_head_pkey`.
pub(super) async fn start_series(
    tx: &mut Transaction<'_, Postgres>,
    shared: SharedColumns<'_>,
    versions: &[NewVersion<'_>],
) -> Result<(), StorageError> {
    let (handles, ts): (Vec<Uuid>, Vec<Uuid>) = versions
        .iter()
        .map(|version| (version.handle, version.t))
        .unzip();
    sqlx::query(
        "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
         SELECT new.handle, $2::proxiima_core.memory_kind, $3, $4, new.t
           FROM unnest($1::uuid[], $5::uuid[]) AS new(handle, t)",
    )
    .bind(&handles)
    .bind(shared.kind)
    .bind(shared.schema_id)
    .bind(shared.owner_id)
    .bind(&ts)
    .execute(tx.as_mut())
    .await
    .map_err(map_err)?;
    Ok(())
}

/// Move the series head to this admission's `t`, refusing a handle already
/// held under a different kind, schema or owner.
async fn advance_series(
    tx: &mut Transaction<'_, Postgres>,
    prepared: &PreparedMemoryAdmissionNew,
) -> Result<(), StorageError> {
    // Preparation mints strictly above the expected head, and the locked
    // comparison rejects a changed head. Reserved lifecycle identities use
    // fresh handles. A successful admission therefore becomes the head even
    // when another process minted its predecessor with a clock ahead of ours.
    let head = sqlx::query(
        "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
         VALUES ($1, $2::proxiima_core.memory_kind, $3, $4, $5)
         ON CONFLICT (handle) DO UPDATE SET t = EXCLUDED.t
         WHERE proxiima_core.memory_head.kind = EXCLUDED.kind
           AND proxiima_core.memory_head.schema_id = EXCLUDED.schema_id
           AND proxiima_core.memory_head.owner_id = EXCLUDED.owner_id
         RETURNING handle",
    )
    .bind(prepared.handle)
    .bind(prepared.kind)
    .bind(prepared.draft.schema_id.as_str())
    .bind(prepared.owner_id)
    .bind(prepared.t)
    .fetch_optional(tx.as_mut())
    .await
    .map_err(map_err)?;
    if head.is_none() {
        return Err(StorageError::ConstraintViolation(
            "memory_head kind/schema/owner mismatch".into(),
        ));
    }
    Ok(())
}

/// The language a Memory row is stamped with: the draft's own, or `None`
/// (the deployment configuration) when it named none or asked for the
/// deployment default. The projection row's language follows the same
/// draft, so a rebuild from the Memory row projects the words alike.
fn stamped_language(draft_language: Option<&str>) -> Option<&str> {
    draft_language.filter(|language| {
        *language != proxiima_core::lexical_language::LEXICAL_LANGUAGE_DEPLOYMENT_DEFAULT
    })
}

/// Append the immutable Memory rows of `versions`, the other-store reads
/// they share and their sketches. Their series heads are there already.
pub(super) async fn insert_versions(
    tx: &mut Transaction<'_, Postgres>,
    shared: SharedColumns<'_>,
    versions: &[NewVersion<'_>],
    other_store_reads: &[Uuid],
) -> Result<(), StorageError> {
    // `Proxiima.Memory.versionAction`.
    fn column<'a, T>(versions: &[NewVersion<'a>], of: impl Fn(&NewVersion<'a>) -> T) -> Vec<T> {
        versions.iter().map(of).collect()
    }
    let ts = column(versions, |version| version.t);
    sqlx::query(
        "INSERT INTO proxiima_core.memory
            (handle, t, kind, owner_id, schema_id, source_id, ingest_key, blob_id,
             content_id, origins, refs, goal_refs, guided_by, sidecar_tables, occurred_at, \"by\", via, forked_from,
             lexical_language, reads)
         SELECT new.handle, new.t, $3::proxiima_core.memory_kind, $4, $5, new.source_id,
                new.ingest_key, new.blob_id, new.content_id, $10, $11, $12, $13, $14,
                new.occurred_at, $16, $17, $18,
                COALESCE(new.lexical_language::regconfig, proxiima_core.lexical_config()), $20
           FROM unnest($1::uuid[], $2::uuid[], $6::text[], $7::text[], $8::uuid[], $9::uuid[],
                       $15::timestamptz[], $19::text[])
                AS new(handle, t, source_id, ingest_key, blob_id, content_id, occurred_at,
                       lexical_language)",
    )
    .bind(column(versions, |version| version.handle))
    .bind(&ts)
    .bind(shared.kind)
    .bind(shared.owner_id)
    .bind(shared.schema_id)
    .bind(column(versions, |version| version.source_id))
    .bind(column(versions, |version| version.ingest_key))
    .bind(column(versions, |version| version.blob_id))
    .bind(column(versions, |version| version.content_id))
    .bind(shared.origins)
    .bind(shared.refs)
    .bind(shared.goal_refs)
    .bind(shared.guided_by)
    .bind(shared.sidecar_tables)
    .bind(column(versions, |version| version.occurred_at))
    // `Proxiima.Identity.versionWriter`.
    .bind(shared.writer.by)
    .bind(shared.writer.via)
    .bind(shared.forked_from)
    .bind(column(versions, |version| stamped_language(version.lexical_language)))
    .bind(shared.read_pins)
    .execute(tx.as_mut())
    .await
    .map_err(map_err)?;
    record_other_store_reads(tx, &ts, other_store_reads).await?;
    let sketches = column(versions, |version| (version.t, version.sketch));
    super::sketch::upsert_sketches(tx, shared.owner_id, shared.kind.into(), &sketches).await
}

/// Project authorized endpoints to the UUID array stored by Postgres while
/// preserving declaration order and removing duplicate pins. Origins are a
/// Memory-only column; a Goal origin is a malformed authorized carrier and
/// must not be silently discarded.
fn pin_memory_ids(pins: &[EdgeEndpoint]) -> Result<Vec<Uuid>, StorageError> {
    let mut ids = Vec::with_capacity(pins.len());
    for pin in pins {
        let Some(memory_id) = pin.memory_id() else {
            return Err(StorageError::ConstraintViolation(
                "memory origins must target a Memory".into(),
            ));
        };
        let id = memory_id.into_inner();
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    Ok(ids)
}

/// Split reference endpoints into the two columns that now carry them:
/// `memory.refs` for Memory targets, `memory.goal_refs` for Goal targets.
/// The column is the type — the trigger checks each against its own spine —
/// so the endpoint kind survives persistence instead of being re-derived by
/// every reader. Declaration order is preserved within each column and
/// duplicate pins are dropped.
pub(crate) fn pin_reference_ids(pins: &[EdgeEndpoint]) -> (Vec<Uuid>, Vec<Uuid>) {
    let mut memory_ids = Vec::with_capacity(pins.len());
    let mut goal_ids = Vec::new();
    // `Causa.principle_4_the_field_fixes_the_kind`.
    for pin in pins {
        let id = pin.entity_id();
        let column = if matches!(pin.entity(), proxiima_core::EntityRef::Goal(_)) {
            &mut goal_ids
        } else {
            &mut memory_ids
        };
        if !column.contains(&id) {
            column.push(id);
        }
    }
    (memory_ids, goal_ids)
}

/// Read one admission row by `t`, inside the caller's transaction.
///
/// Test-only, and the gate says so rather than a comment: the only consumer
/// is the suite below, which asserts on the row a write just landed before
/// that write commits. The authorized read surface is the query ports; this
/// reaches the table directly and must not become a second one.
#[cfg(test)]
pub(crate) async fn read_memory_by_t(
    tx: &mut Transaction<'_, Postgres>,
    t: Uuid,
) -> Result<Option<MemoryRow>, StorageError> {
    sqlx::query_as::<_, MemoryRow>(
        "SELECT handle, t, kind::text, owner_id, \"by\", via, source_id, ingest_key, origins, refs, goal_refs,
                occurred_at
           FROM proxiima_core.memory_including_forgotten
          WHERE t = $1",
    )
    .bind(t)
    .fetch_optional(tx.as_mut())
    .await
    .map_err(map_err)
}

/// Read a series' current head row, inside the caller's transaction.
/// Test-only for the same reason as [`read_memory_by_t`].
#[cfg(test)]
pub(crate) async fn read_memory_head(
    tx: &mut Transaction<'_, Postgres>,
    handle: Uuid,
) -> Result<Option<MemoryRow>, StorageError> {
    sqlx::query_as::<_, MemoryRow>(
        "SELECT m.handle, m.t, m.kind::text, m.owner_id, m.\"by\", m.via, m.source_id, m.ingest_key,
                m.origins, m.refs, m.goal_refs, m.occurred_at
           FROM proxiima_core.memory_head h
           JOIN proxiima_core.memory_including_forgotten m ON m.handle = h.handle AND m.t = h.t
          WHERE h.handle = $1",
    )
    .bind(handle)
    .fetch_optional(tx.as_mut())
    .await
    .map_err(map_err)
}

#[cfg(test)]
mod revision_tests {
    use super::{RevisionAction, Uuid, revision_action};

    #[test]
    fn revision_action_matches_ledger_vectors() {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../../core/tests/ledger_vectors.json"))
                .expect("ledger vectors are valid JSON");
        let rows = vectors["Proxiima.Memory.revisionAction"]
            .as_array()
            .expect("revision action vectors");
        assert_eq!(rows.len(), 8);
        let named = Uuid::now_v7();
        for row in rows {
            let [key_committed, requires_head, named_is_head] =
                [0, 1, 2].map(|at| row["in"][at].as_bool().expect("a decision input"));
            let head = if named_is_head { named } else { Uuid::now_v7() };
            let action = revision_action(
                key_committed.then_some(()),
                requires_head.then_some(named),
                Some(head),
            );
            let expected = match row["out"].as_str().expect("an action") {
                "replayStoredVersion" => RevisionAction::ReplayStoredVersion(()),
                "refuseMovedHead" => RevisionAction::RefuseMovedHead { named },
                "appendVersion" => RevisionAction::AppendVersion,
                other => panic!("unknown revision action {other}"),
            };
            assert_eq!(action, expected, "{row}");
        }
    }
}

// The admission-row suite. Crate-internal for the same reason the verb is:
// it reads the row back through `read_memory_by_t` / `read_memory_head`
// inside the write's own transaction, which is not something the read ports
// offer and should not be.
#[cfg(test)]
#[path = "memory_timeseries_pg_tests.rs"]
mod memory_timeseries_pg_tests;
