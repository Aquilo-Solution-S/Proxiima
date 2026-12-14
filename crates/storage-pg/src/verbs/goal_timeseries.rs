//! Goal timeseries write.
#![allow(clippy::missing_errors_doc, clippy::doc_markdown)]

use proxiima_core::publication::PublicationStamp;
use proxiima_core::verbs::fact_ingest::{FactIngestOutcome, FactWriteCommand};
use proxiima_core::verbs::goal_write::{GoalState, IdempotencyKey};
use proxiima_core::{
    FactPayload, GoalChange, GoalChangeV1, GoalId, OwnerId, SchemaVersion, SidecarPayload,
    StorageError,
};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use crate::error::map_err;
use crate::pg_enums::{PgMemoryKind, PgSketchKind};
use crate::sidecars::PgSidecarRegistryFrozen;
use crate::verbs::memory_timeseries::ingest_unpinned_fact_at;

pub const WRITE_ACT_SCHEMA: &str = "core/write-act-v1";

/// The join from a stored request key (`$1` owner, `$2` key, `$3` the series
/// an edit's key is scoped to, none for a caller's) to the Goal version it
/// admitted, in one key space. A caller's key is found through its declaration
/// or else its row; an edit's key lives only in its declaration. The space is
/// SQL text, not a bound value, so even a generic plan reads that space's
/// partial unique index.
macro_rules! goal_request_join {
    (caller) => {
        "
           FROM (VALUES ($1::uuid, $2::text)) request(owner_id, request_id)
           LEFT JOIN proxiima_core.goal_replay_declaration d
             ON d.owner_id = request.owner_id AND d.request_id = request.request_id
            AND NOT d.edit_request
           LEFT JOIN proxiima_core.goal admitted
             ON admitted.owner_id = request.owner_id AND admitted.request_id = request.request_id
            AND NOT admitted.edit_request
           JOIN proxiima_core.goal g ON g.t = COALESCE(d.goal_t, admitted.t)
          WHERE $3::uuid IS NULL"
    };
    (edit) => {
        "
           FROM proxiima_core.goal_replay_declaration d
           JOIN proxiima_core.goal g ON g.t = d.goal_t
          WHERE d.owner_id = $1 AND d.request_id = $2 AND d.edit_request AND d.prior_handle = $3"
    };
}
pub(crate) use goal_request_join;

/// The key a Goal write is admitted under. An edit's key is the caller's key
/// scoped to the series of the Goal it edits, in a key space of its own (the
/// `edit_request` column), so no caller's key meets it
/// (`Proxiima.Goals.requestReplay`). It lives only in the edit's replay
/// declaration, beside the predecessor and series the database holds it to:
/// the version an edit writes stores its own id as its `request_id`, so no
/// second copy of the key can go stale.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalRequestKey {
    Caller(IdempotencyKey),
    Edit(GoalEditKey),
}

/// The key of an edit of one Goal; only this crate's edit verbs build it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalEditKey {
    /// The version the edit is made from.
    prior: Uuid,
    /// That version's series: the scope of the key.
    series: Uuid,
    key: IdempotencyKey,
}

impl GoalEditKey {
    /// The edit of version `prior`, of the Goal series `series`, under the
    /// caller's `key`.
    pub(crate) fn new(prior: Uuid, series: Uuid, key: IdempotencyKey) -> Self {
        Self { prior, series, key }
    }
}

impl GoalRequestKey {
    /// The key space: `true` for an edit's key.
    pub(crate) const fn edit_request(&self) -> bool {
        matches!(self, Self::Edit(_))
    }

    /// The series an edit's key is scoped to; a caller's key has none.
    pub(crate) fn series(&self) -> Option<Uuid> {
        match self {
            Self::Caller(_) => None,
            Self::Edit(edit) => Some(edit.series),
        }
    }

    /// The version an edit is made from; a caller's key names none.
    pub(crate) fn prior(&self) -> Option<Uuid> {
        match self {
            Self::Caller(_) => None,
            Self::Edit(edit) => Some(edit.prior),
        }
    }

    /// The `request_id` of the Goal version written under this key: a
    /// caller's key, or for an edit the version's own id `t`.
    pub(crate) fn version_request_id(&self, t: Uuid) -> String {
        match self {
            Self::Caller(key) => key.as_str().to_owned(),
            Self::Edit(_) => t.to_string(),
        }
    }

    /// The caller's key, as a conflict or a refusal names it.
    #[must_use]
    pub fn caller_key(&self) -> &IdempotencyKey {
        match self {
            Self::Caller(key) | Self::Edit(GoalEditKey { key, .. }) => key,
        }
    }
}

#[derive(Debug, Clone)]
pub struct GoalWriteCommand {
    pub handle: Option<Uuid>,
    pub schema_id: String,
    pub title: String,
    /// Prompt text as stored for this version. `None` means it was never recorded.
    pub text: Option<String>,
    pub state: GoalState,
    pub request_id: GoalRequestKey,
    pub close_fact_t: Option<Uuid>,
    pub motivated_by: Vec<Uuid>,
    pub dependency_t: Vec<Uuid>,
    /// This version's own evidence declaration (`Causa.StoredRow`).
    pub evidence_t: Vec<Uuid>,
    /// A modify supplied an empty evidence list: with an empty `evidence_t`
    /// the row revises the evidence to nothing instead of staying silent
    /// (`Proxiima.Goals.rowStatement`). The verbs set it only through
    /// `proxiima_core::StoredEvidence`; the table refuses it beside a list.
    pub evidence_cleared: bool,
    pub mint_write_act: bool,
    /// Attach an already-minted write-act when `mint_write_act` is false.
    pub write_act_t: Option<Uuid>,
    /// Parent series handle initially set by decompose.
    pub parent_handle: Option<Uuid>,
    /// The Goal series this version waits on before it starts
    /// (`Proxiima.Goals.prerequisiteRevision`): series handles, not pins.
    pub prerequisite_handles: Vec<Uuid>,
}

#[derive(Debug, Clone)]
pub struct GoalWriteOutcome {
    pub handle: Uuid,
    pub t: Uuid,
    pub write_act_t: Option<Uuid>,
    pub replay: bool,
}

/// A reserved lifecycle Fact identity. Its row is written only under the complete lock union.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ReservedFactIdentity {
    pub(crate) handle: Uuid,
    pub(crate) t: Uuid,
}

/// A Goal write prepared before acquiring the lifecycle lock union.
#[derive(Debug)]
pub(crate) struct PreparedGoalWrite {
    fresh_handle: bool,
    owner: OwnerId,
    owner_id: Uuid,
    writer: proxiima_core::WriterAttribution,
    handle: Uuid,
    t: Uuid,
    /// The predecessor named by the successor request, even if it was already stale.
    expected_prior_t: Option<Uuid>,
    /// The head seen during preparation, re-read under `FOR UPDATE` after the lifecycle lock.
    expected_head_t: Option<Uuid>,
    command: GoalWriteCommand,
    targets: Vec<Uuid>,
    /// The store this write mints into. Other store numbers identify evidence read at its source.
    store_number: u16,
    write_act_identity: Option<ReservedFactIdentity>,
    close_fact_identity: Option<ReservedFactIdentity>,
    /// Joins the lock union. The `GoalChangeFact` owns the identity used for persistence.
    change_fact_identity: Option<ReservedFactIdentity>,
    /// What this version records about the change that writes it
    /// (`Proxiima.Goals.changeRecord`). A write the Goal verbs did not
    /// prepare (a test fixture's) records none.
    record: proxiima_core::GoalRevisionChange,
    /// The series this version follows up (`Proxiima.Goals.followRevision`).
    follows_handle: Option<Uuid>,
}

impl PreparedGoalWrite {
    /// The goal series this write appends to.
    pub(crate) const fn handle(&self) -> Uuid {
        self.handle
    }

    /// The version this write appends.
    pub(crate) const fn t(&self) -> Uuid {
        self.t
    }

    /// The change this version records (`Proxiima.Goals.changeRecord`).
    pub(crate) const fn record(&self) -> &proxiima_core::GoalRevisionChange {
        &self.record
    }

    /// The head this write replaces, as its compare-and-set requires it;
    /// none when it starts the series.
    pub(crate) const fn expected_head_t(&self) -> Option<Uuid> {
        self.expected_head_t
    }

    /// Every Fact identity this write reserved: the write-act, the close
    /// Fact and the goal-change Fact.
    fn lifecycle_identities(&self) -> impl Iterator<Item = ReservedFactIdentity> {
        [
            self.write_act_identity,
            self.close_fact_identity,
            self.change_fact_identity,
        ]
        .into_iter()
        .flatten()
    }

    #[cfg(test)]
    pub(crate) fn reserved_write_act_t(&self) -> Option<Uuid> {
        self.write_act_identity.map(|identity| identity.t)
    }

    #[cfg(test)]
    pub(crate) fn reserved_close_fact_t(&self) -> Option<Uuid> {
        self.close_fact_identity.map(|identity| identity.t)
    }
}

#[derive(Debug)]
pub(crate) enum GoalWritePreparation {
    Replay(GoalWriteOutcome),
    New(Box<PreparedGoalWrite>),
}

/// Existing canonical replay target for `(owner, request_id)`, if any.
#[derive(Debug, Clone, Copy)]
pub(crate) struct GoalRequestRow {
    pub handle: Uuid,
    pub t: Uuid,
    pub write_act_t: Option<Uuid>,
}

/// Look up the canonical request row, with a fallback to the admitted Goal
/// when its replay declaration is absent.
pub(crate) async fn load_goal_by_request_id(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    request_id: &GoalRequestKey,
) -> Result<Option<GoalRequestRow>, StorageError> {
    macro_rules! probe {
        ($space:tt) => {
            concat!(
                "SELECT g.handle, g.t, g.write_act_t",
                goal_request_join!($space)
            )
        };
    }
    let sql = match request_id {
        GoalRequestKey::Caller(_) => probe!(caller),
        GoalRequestKey::Edit(_) => probe!(edit),
    };
    let row = sqlx::query_as::<_, (Uuid, Uuid, Option<Uuid>)>(sql)
        .bind(owner.into_inner())
        .bind(request_id.caller_key().as_str())
        .bind(request_id.series())
        .fetch_optional(tx.as_mut())
        .await
        .map_err(map_err)?;
    Ok(row.map(|(handle, t, write_act_t)| GoalRequestRow {
        handle,
        t,
        write_act_t,
    }))
}

pub(crate) fn reserve_fact_identity(store_number: u16) -> ReservedFactIdentity {
    let t = proxiima_core::new_memory_uuid(store_number);
    ReservedFactIdentity {
        handle: proxiima_core::new_memory_uuid(store_number),
        t,
    }
}

pub(crate) async fn ingest_write_act_at(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    writer: proxiima_core::WriterAttribution,
    identity: ReservedFactIdentity,
) -> Result<FactIngestOutcome, StorageError> {
    let draft = FactWriteCommand {
        schema_id: proxiima_core::SchemaId::new(WRITE_ACT_SCHEMA.to_string()),
        schema_version: proxiima_core::SchemaVersion::new(1),
        handle: Some(identity.handle),
        source_id: None,
        ingest_key: None,
        payload: Vec::new(),
        rendered_text: None,
        lexical_language: None,
        receipt: None,
        occurred_at: None,
        citation: None,
        additional_references: Vec::new(),
        refs: Vec::new(),
        blob_id: None,
        kind: proxiima_core::MemoryKind::Fact,
        request: None,
    };
    ingest_unpinned_fact_at(
        tx,
        owner,
        writer,
        &draft,
        (identity.handle, identity.t),
        &[],
    )
    .await
    .map(|(outcome, _)| outcome)
}

/// Test-fixtures only: it writes `draft.text` as given and carries nothing.
/// Production writes go through the Goal write verbs (`goal_write`).
#[cfg(any(test, feature = "testkit"))]
pub async fn write_goal(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    writer: proxiima_core::WriterAttribution,
    draft: &GoalWriteCommand,
    store_number: u16,
) -> Result<GoalWriteOutcome, StorageError> {
    if let Some(existing) = load_goal_by_request_id(tx, owner, &draft.request_id).await? {
        return Ok(GoalWriteOutcome {
            handle: existing.handle,
            t: existing.t,
            write_act_t: existing.write_act_t,
            replay: true,
        });
    }
    match prepare_goal_write(tx, owner, writer, draft, None, store_number).await? {
        GoalWritePreparation::Replay(outcome) => Ok(outcome),
        GoalWritePreparation::New(prepared) => {
            lock_prepared_goal_write(tx, &prepared).await?;
            persist_prepared_goal_write(tx, &prepared).await
        }
    }
}

/// Prepare a low-level write after command replay comparison. A request row
/// short-circuits before owner creation, UUID minting, or head mutation.
pub(crate) async fn prepare_goal_write(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    writer: proxiima_core::WriterAttribution,
    draft: &GoalWriteCommand,
    expected_prior_t: Option<Uuid>,
    store_number: u16,
) -> Result<GoalWritePreparation, StorageError> {
    if let Some(existing) = load_goal_by_request_id(tx, owner, &draft.request_id).await? {
        return Ok(GoalWritePreparation::Replay(GoalWriteOutcome {
            handle: existing.handle,
            t: existing.t,
            write_act_t: existing.write_act_t,
            replay: true,
        }));
    }

    // Goal admission takes the owner fence before owner-row arbitration. An
    // absent destination owner must never be inserted while a transfer holds
    // its exclusive fence and then wait on that fence with an uncommitted row.
    crate::access::fences::lock_owner_fence_shared_tx(tx, owner).await?;
    let owner_id = crate::access::owner_registry::ensure_owner_row(tx.as_mut(), owner).await?;
    // The fence is held for the entire transaction. An owner erase therefore
    // either waits for this complete Goal (including lifecycle Facts) or
    // observes it in exact-scope revalidation.
    let write_act_identity = if draft.mint_write_act {
        Some(reserve_fact_identity(store_number))
    } else {
        None
    };
    let write_act_t = write_act_identity
        .map(|identity| identity.t)
        .or(draft.write_act_t);
    let handle = draft
        .handle
        .unwrap_or_else(|| proxiima_core::new_memory_uuid(store_number));
    let mut command = draft.clone();
    command.mint_write_act = false;
    command.write_act_t = write_act_t;
    let expected_head_t: Option<Uuid> =
        sqlx::query_scalar("SELECT t FROM proxiima_core.goal_head WHERE handle = $1")
            .bind(handle)
            .fetch_optional(tx.as_mut())
            .await
            .map_err(map_err)?;
    let t = match expected_head_t.max(expected_prior_t) {
        Some(floor) => {
            proxiima_core::new_memory_uuid_after(store_number, floor).ok_or_else(|| {
                StorageError::ConstraintViolation("memory UUID timestamp range exhausted".into())
            })?
        }
        None => proxiima_core::new_memory_uuid(store_number),
    };
    let mut targets = Vec::with_capacity(
        1 + command.motivated_by.len()
            + command.dependency_t.len()
            + command.evidence_t.len()
            + usize::from(command.close_fact_t.is_some())
            + usize::from(command.write_act_t.is_some())
            + usize::from(expected_prior_t.is_some())
            + usize::from(expected_head_t.is_some()),
    );
    targets.push(t);
    targets.extend(expected_prior_t);
    targets.extend(expected_head_t);
    targets.extend(command.motivated_by.iter().copied());
    targets.extend(command.dependency_t.iter().copied());
    targets.extend(command.evidence_t.iter().copied());
    targets.extend(command.close_fact_t);
    targets.extend(command.write_act_t);
    Ok(GoalWritePreparation::New(Box::new(PreparedGoalWrite {
        fresh_handle: draft.handle.is_none(),
        owner: *owner,
        owner_id,
        writer,
        handle,
        t,
        expected_prior_t,
        expected_head_t,
        command,
        targets,
        store_number,
        write_act_identity,
        close_fact_identity: None,
        change_fact_identity: None,
        record: proxiima_core::GoalRevisionChange::Unrecorded,
        follows_handle: None,
    })))
}

/// Record on the prepared version the change that writes it and the series
/// it follows up, both stored in the version's own row.
pub(crate) fn attach_goal_revision_record(
    preparation: GoalWritePreparation,
    record: proxiima_core::GoalRevisionChange,
    follows_handle: Option<Uuid>,
) -> GoalWritePreparation {
    match preparation {
        GoalWritePreparation::Replay(outcome) => GoalWritePreparation::Replay(outcome),
        GoalWritePreparation::New(mut prepared) => {
            prepared.record = record;
            prepared.follows_handle = follows_handle;
            GoalWritePreparation::New(prepared)
        }
    }
}

pub(crate) async fn lock_prepared_goal_write(
    tx: &mut Transaction<'_, Postgres>,
    prepared: &PreparedGoalWrite,
) -> Result<(), StorageError> {
    lock_and_validate_prepared_goal_write(tx, prepared).await
}

/// `Proxiima.Goals.admissionOrder` and `Proxiima.Goals.predecessorArbitration`.
async fn lock_and_validate_prepared_goal_write(
    tx: &mut Transaction<'_, Postgres>,
    prepared: &PreparedGoalWrite,
) -> Result<(), StorageError> {
    crate::access::fences::lock_owner_fence_shared_tx(tx, &prepared.owner).await?;
    let handles = prepared
        .lifecycle_identities()
        .map(|identity| identity.handle)
        .collect::<Vec<_>>();
    crate::verbs::forget::lock_memory_handles_tx(tx, &handles).await?;
    crate::verbs::forget::lock_lifecycle_targets_tx(tx, &prepared.targets).await?;
    let current_head: Option<Uuid> =
        sqlx::query_scalar("SELECT t FROM proxiima_core.goal_head WHERE handle = $1 FOR UPDATE")
            .bind(prepared.handle)
            .fetch_optional(tx.as_mut())
            .await
            .map_err(map_err)?;
    if let Some(expected_prior_t) = prepared.expected_prior_t
        && current_head != Some(expected_prior_t)
    {
        return Err(StorageError::Conflict(
            "goal successor prior is no longer current".into(),
        ));
    }
    if current_head != prepared.expected_head_t {
        return Err(StorageError::Retryable(
            "goal series head changed while preparing successor".into(),
        ));
    }
    Ok(())
}

pub(crate) fn attach_goal_close_fact_reservation(
    preparation: GoalWritePreparation,
    close_fact: Option<ReservedFactIdentity>,
) -> GoalWritePreparation {
    match preparation {
        GoalWritePreparation::Replay(outcome) => GoalWritePreparation::Replay(outcome),
        GoalWritePreparation::New(mut prepared) => {
            if let Some(close_fact) = close_fact {
                prepared.command.close_fact_t = Some(close_fact.t);
                prepared.targets.push(close_fact.t);
                prepared.close_fact_identity = Some(close_fact);
            }
            GoalWritePreparation::New(prepared)
        }
    }
}

/// What a goal write's change Fact is made of, fixed while the write is
/// prepared: the identity it will take, what the write did, and the stamp it
/// is captured with.
#[derive(Debug, Clone)]
pub(crate) struct GoalChangeFact<'a> {
    identity: ReservedFactIdentity,
    change: GoalChange,
    stamp: PublicationStamp<'a>,
}

impl<'a> GoalChangeFact<'a> {
    pub(crate) const fn new(
        identity: ReservedFactIdentity,
        change: GoalChange,
        stamp: PublicationStamp<'a>,
    ) -> Self {
        Self {
            identity,
            change,
            stamp,
        }
    }
}

/// Join the change Fact reservation to the write’s lock union.
pub(crate) fn attach_goal_change_fact_reservation(
    preparation: GoalWritePreparation,
    change_fact: Option<&GoalChangeFact<'_>>,
) -> GoalWritePreparation {
    match preparation {
        GoalWritePreparation::Replay(outcome) => GoalWritePreparation::Replay(outcome),
        GoalWritePreparation::New(mut prepared) => {
            if let Some(change_fact) = change_fact {
                prepared.targets.push(change_fact.identity.t);
                prepared.change_fact_identity = Some(change_fact.identity);
            }
            GoalWritePreparation::New(prepared)
        }
    }
}

/// Compose the change Fact here because storage minted the Goal version and
/// series identities and holds the series lock.
pub(crate) async fn persist_goal_change_fact(
    tx: &mut Transaction<'_, Postgres>,
    sidecars: &PgSidecarRegistryFrozen,
    prepared: &PreparedGoalWrite,
    fact: &GoalChangeFact<'_>,
) -> Result<(), StorageError> {
    // The goal row is in and the series is locked, so the count is this
    // version's position. A version's `t` is the database clock and is no
    // order.
    let revision: i64 =
        sqlx::query_scalar("SELECT count(*) FROM proxiima_core.goal WHERE handle = $1")
            .bind(prepared.handle)
            .fetch_one(tx.as_mut())
            .await
            .map_err(map_err)?;
    let revision = u32::try_from(revision)
        .map_err(|error| StorageError::Internal(format!("goal revision: {error}")))?;
    let revision_position = std::num::NonZeroU32::new(revision)
        .ok_or_else(|| StorageError::Internal("goal revision: the series has no version".into()))?;
    let payload = SidecarPayload::fact(GoalChangeV1 {
        series: prepared.handle,
        goal: GoalId::new(prepared.t),
        prior: prepared.expected_prior_t.map(GoalId::new),
        revision,
        state: prepared.command.state,
        change: fact.change.clone(),
    });
    let data = payload
        .to_protocol_json()
        .map_err(|error| StorageError::Internal(format!("goal change payload: {error}")))?;
    let schema_id = GoalChangeV1::schema_id();
    let schema_version = SchemaVersion::new(GoalChangeV1::SCHEMA_VERSION);
    let plan = fact
        .stamp
        .plan(schema_id.clone(), schema_version, prepared.owner, data);
    let draft = FactWriteCommand {
        schema_id,
        schema_version,
        handle: Some(fact.identity.handle),
        source_id: None,
        ingest_key: None,
        payload: Vec::new(),
        rendered_text: None,
        lexical_language: None,
        receipt: None,
        occurred_at: None,
        citation: None,
        additional_references: Vec::new(),
        refs: Vec::new(),
        blob_id: None,
        kind: proxiima_core::MemoryKind::Fact,
        request: None,
    };
    let tables = sidecars.tables_for_payloads(std::slice::from_ref(&payload))?;
    // A Goal-change Fact uses its reserved identity and pre-held locks without a declared scope or read set.
    let (outcome, occurred_at) = ingest_unpinned_fact_at(
        tx,
        &prepared.owner,
        prepared.writer,
        &draft,
        (fact.identity.handle, fact.identity.t),
        &tables,
    )
    .await?;
    sidecars
        .writing(&draft)
        .insert_memory_sidecar(tx, outcome.memory_id, &payload)
        .await?;
    // The event is about the goal, not about the change Fact's own series:
    // its position is the goal version's revision, counted under the goal
    // series lock above.
    let position = proxiima_core::publication::SubjectPosition::new(
        prepared.handle,
        std::num::NonZeroU64::from(revision_position),
    );
    crate::verbs::publication_outbox::capture_publication_in_tx(
        tx,
        prepared.owner_id,
        outcome.memory_id.into_inner(),
        occurred_at,
        &plan,
        position,
    )
    .await
}

pub(crate) async fn lock_prepared_goal_writes(
    tx: &mut Transaction<'_, Postgres>,
    prepared: &[&GoalWritePreparation],
) -> Result<(), StorageError> {
    let owners = prepared
        .iter()
        .filter_map(|item| match item {
            GoalWritePreparation::New(item) => Some(item.owner),
            GoalWritePreparation::Replay(_) => None,
        })
        .collect::<Vec<_>>();
    crate::access::fences::lock_owner_fences_shared_tx(tx, &owners).await?;
    let mut handles = Vec::new();
    let mut targets = Vec::new();
    for item in prepared {
        if let GoalWritePreparation::New(item) = item {
            handles.extend(item.lifecycle_identities().map(|identity| identity.handle));
            targets.extend(item.targets.iter().copied());
        }
    }
    crate::verbs::forget::lock_memory_handles_tx(tx, &handles).await?;
    crate::verbs::forget::lock_lifecycle_targets_tx(tx, &targets).await
}

pub(crate) async fn persist_prepared_goal_write(
    tx: &mut Transaction<'_, Postgres>,
    prepared: &PreparedGoalWrite,
) -> Result<GoalWriteOutcome, StorageError> {
    // This helper is also called directly by decomposition and crate tests;
    // re-enter the advisory set and re-check the head so persistence remains
    // safe even when a caller already performed the union lock.
    lock_and_validate_prepared_goal_write(tx, prepared).await?;
    revalidate_prepared_goal_targets(tx, prepared).await?;
    persist_goal_lifecycle_rows(tx, prepared).await?;
    advance_goal_head(tx, prepared).await?;
    insert_goal_revision(tx, prepared).await?;
    refresh_goal_sketch(tx, prepared).await?;
    Ok(GoalWriteOutcome {
        handle: prepared.handle,
        t: prepared.t,
        write_act_t: prepared.command.write_act_t,
        replay: false,
    })
}

// `Proxiima.Goals.admissionOrder`.
async fn revalidate_prepared_goal_targets(
    tx: &mut Transaction<'_, Postgres>,
    prepared: &PreparedGoalWrite,
) -> Result<(), StorageError> {
    let reserved_lifecycle = [
        prepared.write_act_identity.map(|identity| identity.t),
        prepared.close_fact_identity.map(|identity| identity.t),
    ];
    validate_goal_targets_live(
        tx,
        &prepared.command,
        &reserved_lifecycle,
        prepared.store_number,
    )
    .await?;
    Ok(())
}

/// Write the lifecycle Facts for the Goal revision.
async fn persist_goal_lifecycle_rows(
    tx: &mut Transaction<'_, Postgres>,
    prepared: &PreparedGoalWrite,
) -> Result<(), StorageError> {
    // Write-act and close Facts use the identities already held in the lock union.
    if let Some(identity) = prepared.write_act_identity {
        ingest_write_act_at(tx, &prepared.owner, prepared.writer, identity).await?;
    }
    if let Some(identity) = prepared.close_fact_identity {
        ingest_write_act_at(tx, &prepared.owner, prepared.writer, identity).await?;
    }
    Ok(())
}

/// Move the series head to the prepared `t`, failing with the conflict the
/// current head implies when the compare-and-set does not apply.
async fn advance_goal_head(
    tx: &mut Transaction<'_, Postgres>,
    prepared: &PreparedGoalWrite,
) -> Result<(), StorageError> {
    if prepared.fresh_handle {
        sqlx::query("INSERT INTO proxiima_core.goal_head (handle, schema_id, owner_id, t) VALUES ($1, $2, $3, $4)")
            .bind(prepared.handle)
            .bind(&prepared.command.schema_id)
            .bind(prepared.owner_id)
            .bind(prepared.t)
            .execute(tx.as_mut())
            .await
            .map_err(map_err)?;
        return Ok(());
    }
    let head = sqlx::query(
        "INSERT INTO proxiima_core.goal_head (handle, schema_id, owner_id, t)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (handle) DO UPDATE SET t = EXCLUDED.t
         WHERE proxiima_core.goal_head.schema_id = EXCLUDED.schema_id
           AND proxiima_core.goal_head.owner_id = EXCLUDED.owner_id
           AND ($5::uuid IS NOT NULL AND proxiima_core.goal_head.t = $5)
         RETURNING handle",
    )
    .bind(prepared.handle)
    .bind(&prepared.command.schema_id)
    .bind(prepared.owner_id)
    .bind(prepared.t)
    .bind(prepared.expected_head_t)
    .fetch_optional(tx.as_mut())
    .await
    .map_err(map_err)?;
    if head.is_some() {
        return Ok(());
    }
    let current: Option<(String, Uuid, Uuid)> = sqlx::query_as(
        "SELECT schema_id, owner_id, t FROM proxiima_core.goal_head WHERE handle = $1",
    )
    .bind(prepared.handle)
    .fetch_optional(tx.as_mut())
    .await
    .map_err(map_err)?;
    Err(goal_head_conflict(prepared, current))
}

/// The error a refused head compare-and-set implies, given the head row as it
/// stands now.
fn goal_head_conflict(
    prepared: &PreparedGoalWrite,
    current: Option<(String, Uuid, Uuid)>,
) -> StorageError {
    match current {
        Some((schema_id, owner_id, _))
            if schema_id != prepared.command.schema_id || owner_id != prepared.owner_id =>
        {
            StorageError::ConstraintViolation("goal_head schema/owner mismatch".into())
        }
        Some((_, _, current_t))
            if prepared
                .expected_prior_t
                .is_some_and(|expected_prior_t| current_t != expected_prior_t) =>
        {
            StorageError::Conflict("goal successor prior is no longer current".into())
        }
        Some(_) => StorageError::Retryable("goal series head changed while persisting Goal".into()),
        None if prepared.expected_prior_t.is_some() => {
            StorageError::Conflict("goal successor prior is no longer current".into())
        }
        None => {
            StorageError::Retryable("goal series head disappeared while persisting Goal".into())
        }
    }
}

/// Append a Goal revision without copying historical assignment.
async fn insert_goal_revision(
    tx: &mut Transaction<'_, Postgres>,
    prepared: &PreparedGoalWrite,
) -> Result<(), StorageError> {
    // Earlier assignment belongs only to the historical version that declared it.
    sqlx::query(
        "INSERT INTO proxiima_core.goal
            (handle, t, owner_id, title, text, state, edit_request, request_id, close_fact_t,
            assignment_t, motivated_by, dependency_t, evidence_t, evidence_cleared, write_act_t,
            \"by\", via, parent_handle, prerequisite_handles, change_kind, change_pending,
            change_reason, change_note, follows_handle)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, NULL, $10, $11, $12, $13, $14, $15, $16, $17,
                 $18, $19, $20, $21, $22, $23)",
    )
    .bind(prepared.handle)
    .bind(prepared.t)
    .bind(prepared.owner_id)
    .bind(&prepared.command.title)
    .bind(prepared.command.text.as_deref())
    .bind(prepared.command.state)
    .bind(prepared.command.request_id.edit_request())
    .bind(prepared.command.request_id.version_request_id(prepared.t))
    .bind(prepared.command.close_fact_t)
    .bind(&prepared.command.motivated_by)
    .bind(&prepared.command.dependency_t)
    .bind(&prepared.command.evidence_t)
    .bind(prepared.command.evidence_cleared)
    .bind(prepared.command.write_act_t)
    .bind(prepared.writer.by)
    .bind(prepared.writer.via)
    .bind(prepared.command.parent_handle)
    .bind(&prepared.command.prerequisite_handles)
    .bind(prepared.record.kind())
    .bind(prepared.record.pause().map(|(pending, _)| pending))
    .bind(prepared.record.pause().map(|(_, reason)| reason.as_str()))
    .bind(prepared.record.note().map(proxiima_core::GoalNote::as_str))
    .bind(prepared.follows_handle)
    .execute(tx.as_mut())
    .await
    .map_err(map_err)?;
    Ok(())
}

/// Refresh the Goal sketch.
async fn refresh_goal_sketch(
    tx: &mut Transaction<'_, Postgres>,
    prepared: &PreparedGoalWrite,
) -> Result<(), StorageError> {
    crate::verbs::sketch::upsert_sketch(
        tx,
        prepared.owner_id,
        prepared.t,
        PgSketchKind::Goal,
        &prepared.command.title,
    )
    .await?;
    Ok(())
}

async fn validate_goal_targets_live(
    tx: &mut Transaction<'_, Postgres>,
    draft: &GoalWriteCommand,
    reserved_lifecycle: &[Option<Uuid>; 2],
    store_number: u16,
) -> Result<(), StorageError> {
    // A successor readmits local targets under lock. An older Goal may retain historical pins.
    for motivation in &draft.motivated_by {
        ensure_live_memory_kind(
            tx,
            *motivation,
            "goal motivation perspective",
            &[PgMemoryKind::Perspective],
        )
        .await?;
    }
    for dependency in &draft.dependency_t {
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM proxiima_core.goal WHERE t = $1)")
                .bind(dependency)
                .fetch_one(tx.as_mut())
                .await
                .map_err(map_err)?;
        if !exists {
            return Err(StorageError::ConstraintViolation(
                "goal dependency does not exist".into(),
            ));
        }
    }
    for evidence in draft
        .evidence_t
        .iter()
        .filter(|evidence| proxiima_core::memory_store_number(**evidence) == store_number)
    {
        ensure_live_memory_kind(
            tx,
            *evidence,
            "goal evidence",
            &[PgMemoryKind::Fact, PgMemoryKind::Abstraction],
        )
        .await?;
    }
    for target in [draft.close_fact_t, draft.write_act_t]
        .into_iter()
        .flatten()
    {
        if reserved_lifecycle.contains(&Some(target)) {
            continue;
        }
        ensure_live_memory_kind(tx, target, "goal lifecycle Fact", &[PgMemoryKind::Fact]).await?;
    }
    Ok(())
}

async fn ensure_live_memory_kind(
    tx: &mut Transaction<'_, Postgres>,
    t: Uuid,
    label: &str,
    allowed: &[PgMemoryKind],
) -> Result<(), StorageError> {
    let kind: Option<PgMemoryKind> = sqlx::query_scalar(
        "SELECT kind FROM proxiima_core.live_memory
             WHERE t = $1",
    )
    .bind(t)
    .fetch_optional(tx.as_mut())
    .await
    .map_err(map_err)?;
    let Some(kind) = kind else {
        return Err(StorageError::ConstraintViolation(format!(
            "{label} does not exist"
        )));
    };
    if allowed.contains(&kind) {
        Ok(())
    } else {
        let allowed = allowed.iter().map(|kind| kind.label()).collect::<Vec<_>>();
        Err(StorageError::ConstraintViolation(format!(
            "{label} must be {}",
            allowed.join(" or ")
        )))
    }
}
