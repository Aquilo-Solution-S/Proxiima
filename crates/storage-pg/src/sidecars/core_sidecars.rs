use super::{
    GoalId, MemoryId, PgGoalSidecar, PgMemoryPayload, PgMemoryPayloadBatchFuture, PgMemorySidecar,
    PgSidecarFuture, PgSidecarReadCtx, PgSidecarRegistry, PgSidecarRegistryFrozen, Postgres,
    SidecarInsertPermit, SidecarPayload, StorageError, Transaction,
};
use proxiima_core::StoredInterpretationError;
use proxiima_core::verbs::schema::PayloadKind;

fn parse_utterance_speaker(value: &str) -> Result<proxiima_core::Speaker, StorageError> {
    match value {
        "user" => Ok(proxiima_core::Speaker::User),
        "agent" => Ok(proxiima_core::Speaker::Agent),
        other => Err(StorageError::Internal(format!(
            "invalid utterance speaker {other}"
        ))),
    }
}

crate::pg_sidecar! {
    payload: proxiima_core::WriteActV1,
    row: WriteActPayloadRow,
    kinds: [Fact],
    table: "proxiima_core.write_act_v1",
    key: t,
    fields: {
        episode_id => episode_id: (uuid),
    },
}

crate::pg_sidecar! {
    payload: proxiima_core::AgentNoteV1,
    row: AgentNotePayloadRow,
    kinds: [Fact],
    table: "proxiima_core.agent_note_v1",
    key: t,
    fields: {
        note_id => note_id: (uuid),
        title => title: (text),
        body => body: (text),
        tags => tags: (text_array),
        idempotency_key => idempotency_key: (opt_text),
    },
}

crate::pg_sidecar! {
    payload: proxiima_core::UtteranceV1,
    row: UtterancePayloadRow,
    kinds: [Fact],
    table: "proxiima_core.utterance_v1",
    key: t,
    fields: {
        speaker => speaker: (enum {
            to_str: proxiima_core::Speaker::as_str,
            pg_type: "text",
            from_str: parse_utterance_speaker
        }),
        conversation_id => conversation_id: (text),
        text => text: (text),
    },
}

crate::pg_sidecar! {
    payload: proxiima_core::UploadV1,
    row: UploadPayloadRow,
    kinds: [Fact],
    table: "proxiima_core.upload_v1",
    key: t,
    fields: {
        filename => filename: (text),
        mime => mime: (text),
        byte_len => byte_len: (u64_as_i64),
        content_hash => content_hash: (text),
    },
}

crate::pg_sidecar! {
    payload: proxiima_core::AgentDerivationV1,
    row: AgentDerivationPayloadRow,
    kinds: [Abstraction, Perspective],
    table: "proxiima_core.agent_derivation_v1",
    key: t,
    fork: copy,
    fields: {
        title => title: (text),
        body => body: (text),
        tags => tags: (text_array),
        idempotency_key => idempotency_key: (opt_text),
        model_id => model_id: (text),
        client_name => client_name: (text),
        client_version => client_version: (text),
    },
}

impl PgGoalSidecar for proxiima_core::TaskGoalV1 {
    fn insert_goal_sidecar<'t>(
        &'t self,
        tx: &'t mut Transaction<'_, Postgres>,
        goal_id: GoalId,
    ) -> PgSidecarFuture<'t> {
        Box::pin(async move {
            sqlx::query(
                "INSERT INTO proxiima_core.task_goal_v1 (t, due_at, priority)
                 VALUES ($1, $2, $3::proxiima_core.task_priority)",
            )
            .bind(goal_id.into_inner())
            .bind(self.due_at)
            .bind(self.priority.map(proxiima_core::TaskPriority::as_str))
            .execute(tx.as_mut())
            .await
            .map_err(crate::error::map_err)?;
            Ok(())
        })
    }

    fn copy_goal_sidecar<'t>(
        tx: &'t mut Transaction<'_, Postgres>,
        goal_id: GoalId,
        source_goal_id: GoalId,
    ) -> PgSidecarFuture<'t> {
        Box::pin(async move {
            let result = sqlx::query(
                "INSERT INTO proxiima_core.task_goal_v1 (t, due_at, priority)
                 SELECT $1, due_at, priority
                   FROM proxiima_core.task_goal_v1
                  WHERE t = $2",
            )
            .bind(goal_id.into_inner())
            .bind(source_goal_id.into_inner())
            .execute(tx.as_mut())
            .await
            .map_err(crate::error::map_err)?;
            if result.rows_affected() == 0 {
                return Err(StorageError::ConstraintViolation(format!(
                    "missing source Goal sidecar for {}",
                    source_goal_id.into_inner(),
                )));
            }
            Ok(())
        })
    }
}

/// The interpretation Perspective.
///
/// The sidecar macro does not map a bounded smallint or parallel columns to typed pairs.
#[derive(Debug, sqlx::FromRow)]
struct InterpretationPayloadRow {
    t: uuid::Uuid,
    claim: String,
    confidence: i16,
    subject_memory_ids: Vec<uuid::Uuid>,
    subject_kinds: Vec<crate::pg_enums::PgInterpretationSubjectKind>,
    model_id: String,
    client_name: String,
    client_version: String,
}

impl PgMemorySidecar for proxiima_core::InterpretationV1 {
    fn insert_memory_sidecar<'t>(
        &'t self,
        tx: &'t mut Transaction<'_, Postgres>,
        memory_id: MemoryId,
        _permit: SidecarInsertPermit,
    ) -> PgSidecarFuture<'t> {
        Box::pin(async move {
            let (subject_memory_ids, subject_kinds): (Vec<_>, Vec<_>) = self
                .subjects
                .iter()
                .map(|&(id, kind)| {
                    (
                        id.into_inner(),
                        crate::pg_enums::PgInterpretationSubjectKind::from(kind),
                    )
                })
                .unzip();
            sqlx::query(
                "INSERT INTO proxiima_core.interpretation_v1
                    (t, claim, confidence, subject_memory_ids, subject_kinds,
                     model_id, client_name, client_version)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
            )
            .bind(memory_id.into_inner())
            .bind(&self.claim)
            .bind(i16::from(self.confidence.get()))
            .bind(subject_memory_ids)
            .bind(subject_kinds)
            .bind(&self.model_id)
            .bind(&self.client_name)
            .bind(&self.client_version)
            .execute(tx.as_mut())
            .await
            .map_err(crate::error::map_err)?;
            Ok(())
        })
    }
}

impl PgMemoryPayload for proxiima_core::InterpretationV1 {
    const FORK: super::ForkPolicy = super::ForkPolicy::Copy;
    // The column this table stores its memory `t` under, spelled by
    // every statement below. Freeze holds it equal to the contract
    // `Surface`'s `KeyShape::MemoryT { column }` for proxiima_core.interpretation_v1.
    const OWNER: crate::sidecars::SidecarOwnerMode = crate::sidecars::SidecarOwnerMode::None;
    const MEMORY_KEY_COLUMN: &'static str = "t";

    fn load_batch<'t>(
        ctx: PgSidecarReadCtx<'t>,
        _kind: PayloadKind,
        memory_ids: &'t [MemoryId],
    ) -> PgMemoryPayloadBatchFuture<'t> {
        Box::pin(async move {
            let rows: Vec<InterpretationPayloadRow> = ctx
                .fetch_all_by_memory_ids(
                    "SELECT t, claim, confidence, subject_memory_ids, subject_kinds,
                            model_id, client_name, client_version
                       FROM proxiima_core.interpretation_v1
                      WHERE t = ANY($1::uuid[])",
                    memory_ids,
                )
                .await?;
            rows.into_iter()
                .map(|row| {
                    let memory = MemoryId::new(row.t);
                    let invalid =
                        |reason| StorageError::InvalidStoredInterpretation { memory, reason };
                    let confidence = proxiima_core::InterpretationConfidence::try_from(
                        row.confidence,
                    )
                    .map_err(|_| {
                        invalid(StoredInterpretationError::Confidence {
                            value: row.confidence,
                        })
                    })?;
                    let subjects = proxiima_core::InterpretationV1::subjects_from_columns(
                        row.subject_memory_ids,
                        row.subject_kinds
                            .into_iter()
                            .map(proxiima_core::MemoryKind::from)
                            .collect(),
                    )
                    .map_err(|err| invalid(err.into()))?;
                    Ok((
                        memory,
                        SidecarPayload::perspective(proxiima_core::InterpretationV1 {
                            claim: row.claim,
                            confidence,
                            subjects,
                            model_id: row.model_id,
                            client_name: row.client_name,
                            client_version: row.client_version,
                        }),
                    ))
                })
                .collect()
        })
    }
}

/// One goal write, as `proxiima_core.goal_change_v1` stores it.
///
/// Hand-written rather than `pg_sidecar!`-generated: `change` is a closed
/// enum whose `parent`, `pending` and `reason` live in their own columns, and
/// the macro maps one field to one column. The four columns are cut from the
/// enum by `GoalChange::{kind, parent, pending, reason}` and rebuilt by
/// `GoalChange::from_columns`, the one place a stored row becomes a change.
#[derive(Debug, sqlx::FromRow)]
struct GoalChangePayloadRow {
    t: uuid::Uuid,
    series: uuid::Uuid,
    goal_t: uuid::Uuid,
    prior_t: Option<uuid::Uuid>,
    revision: i32,
    state: proxiima_core::verbs::goal_write::GoalState,
    change_kind: proxiima_core::GoalChangeKind,
    parent_t: Option<uuid::Uuid>,
    pending: Option<proxiima_core::PendingWork>,
    reason: Option<String>,
}

impl PgMemorySidecar for proxiima_core::GoalChangeV1 {
    fn insert_memory_sidecar<'t>(
        &'t self,
        tx: &'t mut Transaction<'_, Postgres>,
        memory_id: MemoryId,
        _permit: SidecarInsertPermit,
    ) -> PgSidecarFuture<'t> {
        Box::pin(async move {
            sqlx::query(
                "INSERT INTO proxiima_core.goal_change_v1
                    (t, series, goal_t, prior_t, revision, state, change_kind, parent_t, pending, reason)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
            )
            .bind(memory_id.into_inner())
            .bind(self.series)
            .bind(self.goal.into_inner())
            .bind(self.prior.map(GoalId::into_inner))
            .bind(
                i32::try_from(self.revision)
                    .map_err(|error| StorageError::Internal(format!("goal revision: {error}")))?,
            )
            .bind(self.state)
            .bind(self.change.kind())
            .bind(self.change.parent().map(GoalId::into_inner))
            .bind(self.change.pending())
            .bind(self.change.reason().map(proxiima_core::PauseReason::as_str))
            .execute(tx.as_mut())
            .await
            .map_err(crate::error::map_err)?;
            Ok(())
        })
    }
}

impl PgMemoryPayload for proxiima_core::GoalChangeV1 {
    // Freeze holds the key column equal to the contract `Surface`'s
    // `KeyShape::MemoryT { column }` for proxiima_core.goal_change_v1.
    const OWNER: crate::sidecars::SidecarOwnerMode = crate::sidecars::SidecarOwnerMode::None;
    const MEMORY_KEY_COLUMN: &'static str = "t";

    fn load_batch<'t>(
        ctx: PgSidecarReadCtx<'t>,
        _kind: PayloadKind,
        memory_ids: &'t [MemoryId],
    ) -> PgMemoryPayloadBatchFuture<'t> {
        Box::pin(async move {
            let rows: Vec<GoalChangePayloadRow> = ctx
                .fetch_all_by_memory_ids(
                    "SELECT t, series, goal_t, prior_t, revision, state, change_kind, parent_t,
                            pending, reason
                       FROM proxiima_core.goal_change_v1
                      WHERE t = ANY($1::uuid[])",
                    memory_ids,
                )
                .await?;
            rows.into_iter()
                .map(|row| {
                    let change = proxiima_core::GoalChange::from_columns(
                        row.change_kind,
                        row.parent_t.map(GoalId::new),
                        row.pending,
                        row.reason,
                    )
                    .map_err(|error| {
                        StorageError::Internal(format!(
                            "goal_change_v1 row for memory {} is not a goal change: {error}",
                            row.t
                        ))
                    })?;
                    let revision = u32::try_from(row.revision).map_err(|error| {
                        StorageError::Internal(format!(
                            "goal_change_v1 row for memory {} has revision {}: {error}",
                            row.t, row.revision
                        ))
                    })?;
                    Ok((
                        MemoryId::new(row.t),
                        SidecarPayload::fact(proxiima_core::GoalChangeV1 {
                            series: row.series,
                            goal: GoalId::new(row.goal_t),
                            prior: row.prior_t.map(GoalId::new),
                            revision,
                            state: row.state,
                            change,
                        }),
                    ))
                })
                .collect()
        })
    }
}

/// A decision and the sentences its version introduces.
///
/// Hand-written because the sentences have two tables of their own, written
/// in the same transaction: the row that follows the decision and the
/// original that stays with its sayer. A decision is written to its sayer's
/// own space, so both start with the memory's owner.
#[derive(Debug, sqlx::FromRow)]
struct DecisionPayloadRow {
    t: uuid::Uuid,
    statement: String,
}

impl PgMemorySidecar for proxiima_core::DecisionV1 {
    fn insert_memory_sidecar<'t>(
        &'t self,
        tx: &'t mut Transaction<'_, Postgres>,
        memory_id: MemoryId,
        _permit: SidecarInsertPermit,
    ) -> PgSidecarFuture<'t> {
        Box::pin(async move {
            hold_quoted_turns(tx, &self.basis.new).await?;
            crate::verbs::decision_proof::hold_conversations(tx, memory_id, &self.basis.new)
                .await?;
            let mut new: Vec<_> = self.basis.new.iter().collect();
            new.sort_by(|a, b| (&a.place, a.slot).cmp(&(&b.place, b.slot)));
            for (new, number) in new.into_iter().zip(1..) {
                insert_sentence(tx, memory_id, new, number).await?;
            }
            crate::verbs::decision_sentences::hold_listed(tx, memory_id, &self.basis.kept).await?;
            let slots: Vec<_> = self
                .basis
                .kept
                .iter()
                .copied()
                .chain(self.basis.new.iter().map(|new| new.slot))
                .collect();
            sqlx::query(concat!(
                "WITH shown AS (
                     INSERT INTO proxiima_core.decision_statement
                        (t, statement, sentences)
                     VALUES ($1, $2, ARRAY(SELECT unnest($3::uuid[]) ORDER BY 1))
                 )
                 INSERT INTO proxiima_core.decision_v1
                    (t, statement, corrects, given_text)
                 SELECT m.t, $2, $4, ",
                crate::verbs::decision_sentences::given_text!("$3::uuid[]", "m.owner_id"),
                " FROM proxiima_core.memory_including_forgotten m
                  WHERE m.t = $1",
            ))
            .bind(memory_id.into_inner())
            .bind(&self.statement)
            .bind(slots)
            .bind(self.basis.corrects.map(MemoryId::into_inner))
            .execute(tx.as_mut())
            .await
            .map_err(crate::error::map_err)?;
            Ok(())
        })
    }
}

/// Hold the turns the sentences were read from until the decision commits.
/// One that was forgotten or erased since then refuses the write; row security
/// hides a forgotten one. The memory row came first, so the owner's fence is
/// held here.
// `Proxiima.Decisions.decideOrder`, `Proxiima.Decisions.DecideStep`,
// `Proxiima.Decisions.readSentenceEnd`,
// `Proxiima.Decisions.a_lost_turn_stores_nothing`,
// `Proxiima.Decisions.a_standing_turn_changes_nothing`.
async fn hold_quoted_turns(
    tx: &mut Transaction<'_, Postgres>,
    new: &[proxiima_core::NewSentence],
) -> Result<(), StorageError> {
    let mut turns: Vec<_> = new
        .iter()
        .filter_map(|new| new.turn.map(MemoryId::into_inner))
        .collect();
    turns.sort_unstable();
    turns.dedup();
    if turns.is_empty() {
        return Ok(());
    }
    // An erase by source and `core_forget` hold the owner's fence only shared: the
    // lock waits for them.
    let held: Vec<uuid::Uuid> = sqlx::query_scalar(
        "SELECT t FROM proxiima_core.memory
          WHERE t = ANY($1::uuid[]) ORDER BY t FOR SHARE",
    )
    .bind(&turns)
    .fetch_all(tx.as_mut())
    .await
    .map_err(crate::error::map_err)?;
    match turns.into_iter().find(|turn| !held.contains(turn)) {
        Some(lost) => Err(StorageError::UnreadableRead {
            memory: MemoryId::new(lost),
        }),
        None => Ok(()),
    }
}

/// `number` counts the sentences this version introduces, in the order said.
/// The row that follows the decision has it instead of the place.
async fn insert_sentence(
    tx: &mut Transaction<'_, Postgres>,
    memory_id: MemoryId,
    new: &proxiima_core::NewSentence,
    number: i64,
) -> Result<(), StorageError> {
    let sentence = &new.sentence;
    sqlx::query(
        "WITH following AS (
             INSERT INTO proxiima_core.decision_sentence
                (t, slot, owner_id, words, speaker, proof, said_at, tool, answers,
                 recorded_apart, \"position\")
             SELECT m.t, $2, m.owner_id, $3, $4, $5, $6, $7, $8, $9, $10
               FROM proxiima_core.memory_including_forgotten m
              WHERE m.t = $1
             RETURNING *
         )
         INSERT INTO proxiima_core.decision_sentence_original
            (t, slot, owner_id, words, speaker, proof, said_at, tool, answers,
             recorded_apart, place, turn, conversation_id, noted_in, noted_by, noted_via)
         SELECT f.t, f.slot, f.owner_id, f.words, f.speaker, f.proof, f.said_at, f.tool,
                f.answers, f.recorded_apart, $11, $12, $13, f.t, m.\"by\", m.via
           FROM following f JOIN proxiima_core.memory_including_forgotten m USING (t)",
    )
    .bind(memory_id.into_inner())
    .bind(new.slot)
    .bind(&sentence.words)
    .bind(sentence.speaker.as_str())
    .bind(sentence.proof.as_str())
    .bind(sentence.said_at)
    .bind(sentence.tool.name())
    .bind(sentence.answers)
    .bind(sentence.recorded_apart)
    .bind(number)
    .bind(new.place.as_bytes())
    .bind(new.proving_turn().map(MemoryId::into_inner))
    .bind(&new.conversation_id)
    .execute(tx.as_mut())
    .await
    .map_err(crate::error::map_err)?;
    Ok(())
}

impl PgMemoryPayload for proxiima_core::DecisionV1 {
    // Freeze holds the key column equal to the contract `Surface`'s
    // `KeyShape::MemoryT { column }` for proxiima_core.decision_v1.
    const OWNER: crate::sidecars::SidecarOwnerMode = crate::sidecars::SidecarOwnerMode::None;
    const MEMORY_KEY_COLUMN: &'static str = "t";

    fn load_batch<'t>(
        ctx: PgSidecarReadCtx<'t>,
        _kind: PayloadKind,
        memory_ids: &'t [MemoryId],
    ) -> PgMemoryPayloadBatchFuture<'t> {
        Box::pin(async move {
            let rows: Vec<DecisionPayloadRow> = ctx
                .fetch_all_by_memory_ids(
                    "SELECT t, statement
                       FROM proxiima_core.decision_statement
                      WHERE t = ANY($1::uuid[])",
                    memory_ids,
                )
                .await?;
            Ok(rows
                .into_iter()
                .map(|row| {
                    (
                        MemoryId::new(row.t),
                        SidecarPayload::fact(proxiima_core::DecisionV1 {
                            statement: row.statement,
                            basis: proxiima_core::DecisionBasis::default(),
                        }),
                    )
                })
                .collect())
        })
    }
}

/// Frozen core sidecar registry used by plain substrate `PgStorage`.
///
/// # Panics
///
/// Panics only if the core hardcoded sidecar registrations drift from
/// the core schema registry.
#[must_use]
pub fn core_pg_sidecars() -> PgSidecarRegistryFrozen {
    let mut registry = PgSidecarRegistry::new();
    register_core_pg_sidecars(&mut registry);
    registry
        .freeze_against(
            &proxiima_core::SpiiceRegistry::new()
                .try_freeze()
                .expect("the core spiice registry freezes"),
        )
        .expect("core PG sidecars match core schema registry")
}

pub fn register_core_pg_sidecars(registry: &mut PgSidecarRegistry) {
    registry.add_fact::<proxiima_core::WriteActV1>();
    registry.add_fact::<proxiima_core::GoalChangeV1>();
    registry.add_fact::<proxiima_core::AgentNoteV1>();
    registry.add_fact::<proxiima_core::DecisionV1>();
    registry.add_fact::<proxiima_core::UtteranceV1>();
    registry.add_fact::<proxiima_core::UploadV1>();
    registry.add_abstraction::<proxiima_core::AgentDerivationV1>();
    registry.add_perspective::<proxiima_core::AgentDerivationV1>();
    registry.add_perspective::<proxiima_core::InterpretationV1>();
    registry.add_goal::<proxiima_core::TaskGoalV1>();
}
