//! Goal timeseries write.
#![allow(clippy::missing_errors_doc, clippy::doc_markdown)]

use std::collections::HashMap;

use proxiima_core::publication::PublicationStamp;
use proxiima_core::verbs::fact_ingest::FactWriteCommand;
use proxiima_core::verbs::goal_write::{GoalState, IdempotencyKey};
use proxiima_core::{
    FactPayload, GoalChange, GoalChangeV1, GoalId, OwnerId, SchemaVersion, SidecarPayload,
    StorageError,
};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

#[cfg(any(test, feature = "testkit"))]
use crate::access::fences::{OwnerStep, take_write_fences_tx};
use crate::error::map_err;
use crate::lifecycle_scope::PgLifecycleScope;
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
    owner: OwnerId,
    writer: proxiima_core::WriterAttribution,
    handle: Uuid,
    t: Uuid,
    /// The version this one replaces, which must still be the head once the
    /// lifecycle locks are held; none for a write that starts its series.
    replaces: Option<Uuid>,
    command: GoalWriteCommand,
    /// What the write names besides itself: another transaction can forget,
    /// erase or move each of them until its lifecycle lock is held.
    named: Vec<Uuid>,
    /// Evidence another store holds and answered the caller's read of.
    read_elsewhere: Vec<Uuid>,
    write_act_identity: Option<ReservedFactIdentity>,
    close_fact_identity: Option<ReservedFactIdentity>,
    /// What this version records about the change that writes it
    /// (`Proxiima.Goals.changeRecord`). A write the Goal verbs did not
    /// prepare (a test fixture's) records none.
    record: proxiima_core::GoalRevisionChange,
    /// The series this version follows up (`Proxiima.Goals.followRevision`).
    follows_handle: Option<Uuid>,
}

/// A prepared Goal write whose transaction holds the lifecycle lock of
/// everything it names and, for a revision, its series head locked and still
/// the version it replaces. Persistence takes nothing else, so no Goal is
/// written before its locks.
#[derive(Debug)]
pub(crate) struct LockedGoalWrite(PreparedGoalWrite);

impl LockedGoalWrite {
    /// The goal series this write appends to.
    pub(crate) const fn handle(&self) -> Uuid {
        self.0.handle
    }

    /// The version this write appends.
    pub(crate) const fn t(&self) -> Uuid {
        self.0.t
    }

    /// The change this version records (`Proxiima.Goals.changeRecord`).
    pub(crate) const fn record(&self) -> &proxiima_core::GoalRevisionChange {
        &self.0.record
    }

    /// How many Memories and Goals this version points to: its motivations,
    /// its dependencies and its own evidence (`Causa.GoalPins`).
    pub(crate) fn pin_count(&self) -> usize {
        let command = &self.0.command;
        command.motivated_by.len() + command.dependency_t.len() + command.evidence_t.len()
    }
}

/// Existing canonical replay target for `(owner, request_id)`, if any.
#[cfg(any(test, feature = "testkit"))]
async fn load_goal_by_request_id(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    request_id: &GoalRequestKey,
) -> Result<Option<GoalWriteOutcome>, StorageError> {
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
    Ok(row.map(|(handle, t, write_act_t)| GoalWriteOutcome {
        handle,
        t,
        write_act_t,
        replay: true,
    }))
}

pub(crate) fn reserve_fact_identity(store_number: u16) -> ReservedFactIdentity {
    let t = proxiima_core::new_memory_uuid(store_number);
    ReservedFactIdentity {
        handle: proxiima_core::new_memory_uuid(store_number),
        t,
    }
}

async fn ingest_write_act_at(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    writer: proxiima_core::WriterAttribution,
    identity: ReservedFactIdentity,
) -> Result<(), StorageError> {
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
    .map(|_| ())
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
        return Ok(existing);
    }
    take_write_fences_tx(tx, owner, OwnerStep::FenceAndRegister, &[]).await?;
    let replaces = match draft.handle {
        Some(handle) => {
            sqlx::query_scalar("SELECT t FROM proxiima_core.goal_head WHERE handle = $1")
                .bind(handle)
                .fetch_optional(tx.as_mut())
                .await
                .map_err(map_err)?
        }
        None => None,
    };
    let elsewhere = |id: &Uuid| proxiima_core::memory_store_number(*id) != store_number;
    let read_elsewhere = draft.evidence_t.iter().copied().filter(elsewhere).collect();
    let prepared = prepare_goal_write(
        owner,
        writer,
        draft.clone(),
        replaces,
        read_elsewhere,
        store_number,
    )?;
    let locked = lock_prepared_goal_write(tx, prepared).await?;
    persist_locked_goal_write(tx, &locked, &proxiima_core::WriteSpaces::declined()).await?;
    Ok(GoalWriteOutcome {
        handle: locked.handle(),
        t: locked.t(),
        write_act_t: locked.0.command.write_act_t,
        replay: false,
    })
}

/// Prepare one Goal version whose request was judged new, for a transaction
/// that holds `owner`'s fence and its `owners` row: an owner erase therefore
/// either waits for the complete Goal (including lifecycle Facts) or observes
/// it in exact-scope revalidation. `replaces` is the version it revises;
/// `read_elsewhere` is its evidence that this store does not hold.
pub(crate) fn prepare_goal_write(
    owner: &OwnerId,
    writer: proxiima_core::WriterAttribution,
    mut command: GoalWriteCommand,
    replaces: Option<Uuid>,
    read_elsewhere: Vec<Uuid>,
    store_number: u16,
) -> Result<PreparedGoalWrite, StorageError> {
    let write_act_identity = command
        .mint_write_act
        .then(|| reserve_fact_identity(store_number));
    command.mint_write_act = false;
    let named = replaces
        .into_iter()
        .chain(command.motivated_by.iter().copied())
        .chain(command.dependency_t.iter().copied())
        .chain(command.evidence_t.iter().copied())
        .chain(command.close_fact_t)
        .chain(command.write_act_t.filter(|_| write_act_identity.is_none()))
        .collect();
    if let Some(identity) = write_act_identity {
        command.write_act_t = Some(identity.t);
    }
    let handle = command
        .handle
        .unwrap_or_else(|| proxiima_core::new_memory_uuid(store_number));
    let t = match replaces {
        Some(prior) => {
            proxiima_core::new_memory_uuid_after(store_number, prior).ok_or_else(|| {
                StorageError::ConstraintViolation("memory UUID timestamp range exhausted".into())
            })?
        }
        None => proxiima_core::new_memory_uuid(store_number),
    };
    // `Proxiima.Goals.GoalState.terminal`.
    let close_fact_identity = (command.close_fact_t.is_none()
        && matches!(command.state, GoalState::Achieved | GoalState::Abandoned))
    .then(|| reserve_fact_identity(store_number));
    if let Some(identity) = close_fact_identity {
        command.close_fact_t = Some(identity.t);
    }
    Ok(PreparedGoalWrite {
        owner: *owner,
        writer,
        handle,
        t,
        replaces,
        command,
        named,
        read_elsewhere,
        write_act_identity,
        close_fact_identity,
        record: proxiima_core::GoalRevisionChange::Unrecorded,
        follows_handle: None,
    })
}

impl PreparedGoalWrite {
    #[cfg(test)]
    pub(crate) fn reserved_write_act_t(&self) -> Option<Uuid> {
        self.write_act_identity.map(|identity| identity.t)
    }

    /// Record on the version the change that writes it and the series it
    /// follows up, both stored in its own row.
    pub(crate) fn recording(
        self,
        record: proxiima_core::GoalRevisionChange,
        follows_handle: Option<Uuid>,
    ) -> Self {
        Self {
            record,
            follows_handle,
            ..self
        }
    }
}

/// Lock what `prepared` names, then its series head
/// (`Proxiima.Goals.admissionOrder`).
pub(crate) async fn lock_prepared_goal_write(
    tx: &mut Transaction<'_, Postgres>,
    prepared: PreparedGoalWrite,
) -> Result<LockedGoalWrite, StorageError> {
    lock_named(tx, std::slice::from_ref(&prepared)).await?;
    lock_head(tx, prepared).await
}

/// Lock what all of `prepared` name as one sorted set, so crossed sets wait
/// for each other in one order, then their series heads.
pub(crate) async fn lock_prepared_goal_writes(
    tx: &mut Transaction<'_, Postgres>,
    prepared: Vec<PreparedGoalWrite>,
) -> Result<Vec<LockedGoalWrite>, StorageError> {
    lock_named(tx, &prepared).await?;
    let mut locked = Vec::with_capacity(prepared.len());
    for write in prepared {
        locked.push(lock_head(tx, write).await?);
    }
    Ok(locked)
}

/// The ids a write mints need no lock before its rows are written: no other
/// transaction can name them, and the pin triggers lock each row's own `t`
/// before it is visible.
async fn lock_named(
    tx: &mut Transaction<'_, Postgres>,
    prepared: &[PreparedGoalWrite],
) -> Result<(), StorageError> {
    let named: Vec<Uuid> = prepared
        .iter()
        .flat_map(|write| write.named.iter().copied())
        .collect();
    if named.is_empty() {
        return Ok(());
    }
    crate::verbs::forget::lock_lifecycle_targets_tx(tx, &named).await
}

/// Lock the head of the series `prepared` revises. The write names the version
/// it replaces, so a head that moved past it is a conflict.
async fn lock_head(
    tx: &mut Transaction<'_, Postgres>,
    prepared: PreparedGoalWrite,
) -> Result<LockedGoalWrite, StorageError> {
    let Some(replaced) = prepared.replaces else {
        return Ok(LockedGoalWrite(prepared));
    };
    let head: Option<Uuid> =
        sqlx::query_scalar("SELECT t FROM proxiima_core.goal_head WHERE handle = $1 FOR UPDATE")
            .bind(prepared.handle)
            .fetch_optional(tx.as_mut())
            .await
            .map_err(map_err)?;
    if head == Some(replaced) {
        Ok(LockedGoalWrite(prepared))
    } else {
        Err(not_the_latest(prepared.handle))
    }
}

/// The refusal of an edit that names a version of the series `goal` which is no
/// longer its head.
pub(super) fn not_the_latest(goal: Uuid) -> StorageError {
    StorageError::Conflict(format!(
        "this is not the latest version of its Goal; name the Goal itself, {goal}"
    ))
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

/// Compose the change Fact here because storage minted the Goal version and
/// series identities and holds the series lock.
pub(crate) async fn persist_goal_change_fact(
    tx: &mut Transaction<'_, Postgres>,
    sidecars: &PgSidecarRegistryFrozen,
    LockedGoalWrite(prepared): &LockedGoalWrite,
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
        prior: prepared.replaces.map(GoalId::new),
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
        prepared.owner.into_inner(),
        outcome.memory_id.into_inner(),
        occurred_at,
        &plan,
        position,
    )
    .await
}

/// Write a Goal version, its lifecycle Facts, its series head, its embedding
/// jobs and its sketch. The version and its jobs land together, as a memory's
/// do (`Proxiima.Embeddings.admissionOrder`).
pub(crate) async fn persist_locked_goal_write(
    tx: &mut Transaction<'_, Postgres>,
    LockedGoalWrite(prepared): &LockedGoalWrite,
    spaces: &proxiima_core::WriteSpaces,
) -> Result<(), StorageError> {
    validate_goal_targets_live(tx, prepared).await?;
    persist_goal_lifecycle_rows(tx, prepared).await?;
    advance_goal_head(tx, prepared).await?;
    insert_goal_revision(tx, prepared).await?;
    crate::verbs::fact_embeddings::enqueue_embedding_jobs_in_tx(
        tx,
        prepared.owner.into_inner(),
        &[prepared.t],
        spaces.spaces(),
    )
    .await?;
    crate::verbs::sketch::upsert_sketch(
        tx,
        prepared.owner.into_inner(),
        prepared.t,
        PgSketchKind::Goal,
        &prepared.command.title,
    )
    .await
}

/// Write the lifecycle Facts for the Goal revision.
async fn persist_goal_lifecycle_rows(
    tx: &mut Transaction<'_, Postgres>,
    prepared: &PreparedGoalWrite,
) -> Result<(), StorageError> {
    let reserved = [prepared.write_act_identity, prepared.close_fact_identity];
    for identity in reserved.into_iter().flatten() {
        ingest_write_act_at(tx, &prepared.owner, prepared.writer, identity).await?;
    }
    Ok(())
}

/// Move the series head to the prepared `t`, or start the series there.
async fn advance_goal_head(
    tx: &mut Transaction<'_, Postgres>,
    prepared: &PreparedGoalWrite,
) -> Result<(), StorageError> {
    let sql = match prepared.replaces {
        None => {
            "INSERT INTO proxiima_core.goal_head (handle, schema_id, owner_id, t)
             VALUES ($1, $2, $3, $4)"
        }
        // The head is locked and current; the series may still be of another
        // schema or owner.
        Some(_) => {
            "UPDATE proxiima_core.goal_head SET t = $4
              WHERE handle = $1 AND schema_id = $2 AND owner_id = $3"
        }
    };
    let moved = sqlx::query(sql)
        .bind(prepared.handle)
        .bind(&prepared.command.schema_id)
        .bind(prepared.owner.into_inner())
        .bind(prepared.t)
        .execute(tx.as_mut())
        .await
        .map_err(map_err)?;
    if moved.rows_affected() == 1 {
        Ok(())
    } else {
        Err(StorageError::ConstraintViolation(
            "goal_head schema/owner mismatch".into(),
        ))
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
    .bind(prepared.owner.into_inner())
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

/// Read every live target again under its lock: a successor readmits its local
/// targets, while an older version may keep historical pins.
async fn validate_goal_targets_live(
    tx: &mut Transaction<'_, Postgres>,
    prepared: &PreparedGoalWrite,
) -> Result<(), StorageError> {
    let command = &prepared.command;
    let evidence = command
        .evidence_t
        .iter()
        .copied()
        .filter(|id| !prepared.read_elsewhere.contains(id));
    let given = [
        (command.write_act_t, prepared.write_act_identity),
        (command.close_fact_t, prepared.close_fact_identity),
    ]
    .into_iter()
    .filter_map(|(fact, reserved)| fact.filter(|_| reserved.is_none()));
    let memories: Vec<(Uuid, MemoryTarget)> = command
        .motivated_by
        .iter()
        .map(|id| (*id, MemoryTarget::Motivation))
        .chain(evidence.map(|id| (id, MemoryTarget::Evidence)))
        .chain(given.map(|id| (id, MemoryTarget::LifecycleFact)))
        .collect();
    if !memories.is_empty() {
        let ids: Vec<Uuid> = memories.iter().map(|(id, _)| *id).collect();
        let kinds = live_memory_kinds(tx, &ids).await?;
        for (id, target) in memories {
            target.admit(kinds.get(&id).copied())?;
        }
    }
    if !command.dependency_t.is_empty() {
        // A version carries the dependencies of the one before it, a Goal
        // forgotten since among them. A new one is of a Goal that shows.
        let lifecycle = PgLifecycleScope::enter(tx.as_mut()).await?;
        let exist = sqlx::query_scalar(
            "SELECT bool_and(EXISTS (
                        SELECT 1 FROM proxiima_core.goal g
                         WHERE g.t = d.t
                           AND (g.forgotten_at IS NULL
                                OR EXISTS (SELECT 1 FROM proxiima_core.goal before
                                            WHERE before.t = $2
                                              AND d.t = ANY(before.dependency_t)))))
               FROM unnest($1::uuid[]) AS d(t)",
        )
        .bind(&command.dependency_t)
        .bind(prepared.replaces)
        .fetch_one(tx.as_mut())
        .await
        .map_err(map_err);
        let every_dependency_exists: bool = lifecycle.finish(tx.as_mut(), exist).await?;
        if !every_dependency_exists {
            return Err(StorageError::ConstraintViolation(
                "goal dependency does not exist".into(),
            ));
        }
    }
    Ok(())
}

/// What a Goal version names a Memory as.
#[derive(Debug, Clone, Copy)]
enum MemoryTarget {
    Motivation,
    Evidence,
    LifecycleFact,
}

impl MemoryTarget {
    fn admit(self, live: Option<PgMemoryKind>) -> Result<(), StorageError> {
        use PgMemoryKind::{Abstraction, Fact, Perspective};
        let refusal = match (self, live) {
            (Self::Motivation, Some(Perspective))
            | (Self::Evidence, Some(Fact | Abstraction))
            | (Self::LifecycleFact, Some(Fact)) => return Ok(()),
            (Self::Motivation, None) => "goal motivation perspective does not exist",
            (Self::Motivation, Some(Fact | Abstraction)) => {
                "goal motivation perspective must be perspective"
            }
            (Self::Evidence, None) => proxiima_core::verbs::goal_write::EVIDENCE_DOES_NOT_EXIST,
            (Self::Evidence, Some(Perspective)) => "evidence must be Fact or Abstraction",
            (Self::LifecycleFact, None) => "goal lifecycle Fact does not exist",
            (Self::LifecycleFact, Some(Abstraction | Perspective)) => {
                "goal lifecycle Fact must be fact"
            }
        };
        Err(StorageError::ConstraintViolation(refusal.into()))
    }
}

/// The kinds of those of `ids` that are live Memories the transaction reads.
pub(crate) async fn live_memory_kinds(
    tx: &mut Transaction<'_, Postgres>,
    ids: &[Uuid],
) -> Result<HashMap<Uuid, PgMemoryKind>, StorageError> {
    let rows: Vec<(Uuid, PgMemoryKind)> =
        sqlx::query_as("SELECT t, kind FROM proxiima_core.live_memory WHERE t = ANY($1::uuid[])")
            .bind(ids)
            .fetch_all(tx.as_mut())
            .await
            .map_err(map_err)?;
    Ok(rows.into_iter().collect())
}
