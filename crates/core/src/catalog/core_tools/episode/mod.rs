//! `core_episode_commit` writes an episode in one owner unit.

mod bind;

use super::memory::{self, AUTHORING_BODY_MAX, AUTHORING_TITLE_MAX, IF_HEAD_DOC};
use crate::catalog::{Replay, ToolEffect};
use futures::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::goal::{GoalPayloadArgs, OPERATOR_AUTHORSHIP, encode_goal_payload};
use super::memory::derive::{
    self, DerivedKind, MAX_SOURCE_HANDLES, core_derive_input_contract_id, core_derive_operator_id,
};
use super::memory::interpret::{
    self, MAX_CLAIM_CHARS, MAX_SUBJECTS, default_confidence, interpretation_memory_id,
    reject_self_subject,
};
use super::memory::remember::{self, NoteWriteInput};
use super::memory::util::{dedup_resolved, parse_idempotency_key, parse_revised_version};
use crate::MemoryKind;
use crate::catalog::validate_trimmed_len;
use crate::engine::GoalCreatePayloadWriteRequest;
use crate::error::ErrorCode;
use crate::memory::payloads::interpretation::CONFIDENCE_MAX;
use crate::memory::payloads::write_act::WriteActV1;
use crate::protocol::tool as protocol_tool;
use crate::verbs::goal_write::{
    GoalEvidenceRef, GoalMotivationRef, GoalTopologyWrite, IdempotencyKey,
};
use crate::{
    DerivationIdentity, DerivedMemory, FactWrite, InterpretationConfidence, InterpretationV1,
    MemoryId, SeriesHandle, UnitOfWork,
};
use crate::{Tool, ToolCtx, ToolError};

use bind::{BindSet, parse_bind, parse_unique_keys};
pub use bind::{EpisodeKey, EpisodeKeyParseError};

const MAX_REMEMBER: usize = crate::ledger!(Proxiima.Admission.episodeRememberMax);
const MAX_STANCE: usize = crate::ledger!(Proxiima.Admission.episodeStanceMax);
const MAX_GOAL: usize = crate::ledger!(Proxiima.Admission.episodeGoalMax);
const MAX_BIND: usize = crate::ledger!(Proxiima.Admission.episodeBindMax);

#[derive(Debug, Default)]
pub struct EpisodeCommitTool;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EpisodeRememberItem {
    #[schemars(length(max = AUTHORING_TITLE_MAX), description = memory::title_doc())]
    pub title: String,
    #[schemars(length(max = AUTHORING_BODY_MAX), description = memory::trimmed_doc(AUTHORING_BODY_MAX))]
    pub body: String,
    #[serde(default)]
    #[schemars(description = memory::tags_doc())]
    pub tags: Vec<String>,
    #[serde(default)]
    #[schemars(description = format!("{} Unique among remember items.", memory::key_length_doc()))]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    #[schemars(description = "Agent-note Fact to revise; needs a new `idempotency_key`.")]
    pub supersedes: Option<String>,
    #[serde(default)]
    #[schemars(description = IF_HEAD_DOC)]
    pub if_head: bool,
}

fn episode_source_description() -> String {
    let kinds = crate::MemoryPinField::Origins
        .admitted(crate::EntityKind::Abstraction)
        .iter()
        .map(|kind| format!("{}s", kind.as_str()))
        .collect::<Vec<_>>()
        .join(" or ");
    format!("1 to {MAX_SOURCE_HANDLES} sources, {kinds} by UUID or `remember:N`.")
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EpisodeDeriveItem {
    #[schemars(length(max = AUTHORING_TITLE_MAX), description = memory::title_doc())]
    pub title: String,
    #[schemars(
        length(max = AUTHORING_BODY_MAX),
        description = memory::trimmed_doc(AUTHORING_BODY_MAX)
    )]
    pub body: String,
    #[serde(default)]
    #[schemars(description = memory::tags_doc())]
    pub tags: Vec<String>,
    #[schemars(
        description = episode_source_description()
    )]
    pub source_handles: Vec<String>,
    #[serde(default)]
    #[schemars(description = memory::model_id_doc())]
    pub model_id: Option<String>,
    #[serde(default)]
    #[schemars(description = memory::key_length_doc())]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    #[schemars(description = "Abstraction to revise; needs a new `idempotency_key`.")]
    pub supersedes: Option<String>,
    #[serde(default)]
    #[schemars(description = IF_HEAD_DOC)]
    pub if_head: bool,
    #[serde(default)]
    #[schemars(description = "Text-search config, ISO 639 / BCP-47 code or 'auto'.")]
    pub language: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EpisodeStanceItem {
    #[schemars(
        length(max = MAX_CLAIM_CHARS),
        description = interpret::claim_doc()
    )]
    pub claim: String,
    #[serde(default = "default_confidence")]
    #[schemars(range(max = CONFIDENCE_MAX), description = interpret::confidence_doc())]
    pub confidence: u8,
    #[schemars(
        description = format!("1 to {MAX_SUBJECTS} memory UUIDs or slots from this call (`remember:N`, `derive`, earlier `stance:N`).")
    )]
    pub subjects: Vec<String>,
    #[serde(default)]
    #[schemars(description = memory::model_id_doc())]
    pub model_id: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EpisodeGoalItem {
    #[serde(flatten)]
    pub payload: GoalPayloadArgs,
    #[serde(default)]
    #[schemars(description = "Fact/Abstraction `<uuid>`, `remember:N` or `derive`.")]
    pub evidence: Vec<String>,
    #[serde(default)]
    #[schemars(description = "Motivating Perspective versions.")]
    pub motivated_by: Vec<String>,
    #[serde(default)]
    #[schemars(description = format!("{} Unique among goal items.", memory::key_length_doc()))]
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EpisodeCommitArgs {
    #[serde(default)]
    #[schemars(length(max = MAX_REMEMBER), description = format!("Up to {MAX_REMEMBER} Facts."))]
    pub remember: Vec<EpisodeRememberItem>,
    #[serde(default)]
    #[schemars(description = "Abstraction to derive.")]
    pub derive: Option<EpisodeDeriveItem>,
    #[serde(default)]
    #[schemars(length(max = MAX_STANCE), description = format!("Up to {MAX_STANCE} Perspectives."))]
    pub stance: Vec<EpisodeStanceItem>,
    #[serde(default)]
    #[schemars(length(max = MAX_GOAL), description = format!("Up to {MAX_GOAL} active Goals."))]
    pub goal: Vec<EpisodeGoalItem>,
    #[serde(default)]
    #[schemars(
        length(max = MAX_BIND),
        description = format!("Link up to {MAX_BIND} new items to the write-act Fact by key (`remember:N`, `derive`, `stance:N`, `goal:N`).")
    )]
    pub bind: Vec<String>,
    #[serde(default)]
    #[schemars(description = "Memory space key; omit for the current owner.")]
    pub space: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct EpisodeCommitOutput {
    pub write_act: String,
    pub remembered: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub derived: Option<String>,
    pub stances: Vec<String>,
    pub goals: Vec<String>,
    pub bound: Vec<String>,
    /// Replayed items whose memory has been forgotten (#488): each answers
    /// with its handle above, nothing was written, and it stays forgotten.
    /// Absent when none is.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub forgotten: Vec<String>,
    /// Items that replayed an earlier write: each answers with its handle
    /// above and wrote nothing. Includes `forgotten`. Absent when none is.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub replayed: Vec<String>,
    /// The versions this episode's items displaced as their series heads.
    /// Absent when none is.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub superseded: Vec<String>,
    /// The owner every item was written in.
    pub owner: uuid::Uuid,
}

struct Slot {
    id: MemoryId,
    handle: String,
    class: MemoryKind,
}

#[derive(Default)]
struct EpisodeSlots {
    remember: Vec<Slot>,
    derive: Option<Slot>,
    stance: Vec<Slot>,
    forgotten: Vec<String>,
    replayed: Vec<String>,
    superseded: Vec<String>,
}

impl EpisodeSlots {
    /// Keeps what an item's admission says beside its handle: a replay, a
    /// forgotten one, or the head it displaced.
    fn admitted(
        &mut self,
        handle: &str,
        replayed: bool,
        forgotten: bool,
        displaced: Option<MemoryId>,
    ) {
        if replayed {
            self.replayed.push(handle.to_owned());
        }
        if forgotten {
            self.forgotten.push(handle.to_owned());
        }
        self.superseded
            .extend(displaced.map(|head| head.into_inner().to_string()));
    }

    /// The remember item whose own write is the head `err` names. That head
    /// rolls back with the call, so the refusal must not send the caller to
    /// it. A replayed item's version was committed before the call.
    fn revised_earlier(&self, err: &crate::error::ProtocolError) -> Option<usize> {
        let head = err
            .existing
            .filter(|_| err.code == ErrorCode::HeadMoved)
            .map(MemoryId::new)?;
        self.remember
            .iter()
            .position(|slot| slot.id == head && !self.replayed.contains(&slot.handle))
    }
}

/// The one context every `episode_commit` write phase needs: the open
/// transaction, the handles minted so far, and the ordered ledger of
/// handles that pinned the write-act.
struct EpisodeWrite<'a> {
    ctx: &'a ToolCtx,
    uow: UnitOfWork<'a>,
    bind: &'a BindSet,
    owner: crate::OwnerId,
    /// Caller-supplied space key (same as `EpisodeCommitArgs.space`).
    space: Option<&'a str>,
    act_id: MemoryId,
    slots: EpisodeSlots,
    bound: Vec<String>,
}

impl Tool for EpisodeCommitTool {
    const OPEN_WORLD: bool = false;
    const NAME: &'static str = protocol_tool::CORE_EPISODE_COMMIT;
    const TITLE: &'static str = "Commit an episode";
    const DESCRIPTION: &'static str = "Write several items in one transaction, in this order: Facts (remember), one Abstraction (derive), interpretation Perspectives (stance), Active Goals (goal); at least one item. Later items can name earlier ones by 0-based key (`remember:N`, `derive`, `stance:N`). Also writes a write-act Fact; items listed in bind reference it.";
    const EFFECT: Option<ToolEffect> = Some(ToolEffect::Additive(Replay::NonIdempotent));
    type Args = EpisodeCommitArgs;
    type Output = EpisodeCommitOutput;

    fn call(
        ctx: ToolCtx,
        args: EpisodeCommitArgs,
    ) -> BoxFuture<'static, Result<EpisodeCommitOutput, ToolError>> {
        Box::pin(async move { episode_commit(ctx, args).await })
    }
}

async fn episode_commit(
    ctx: ToolCtx,
    args: EpisodeCommitArgs,
) -> Result<EpisodeCommitOutput, ToolError> {
    validate_episode_shape(&args)?;
    let remembered = parse_unique_keys(
        &args.remember,
        |item| item.idempotency_key.as_deref(),
        "remember",
    )?;
    let goals = parse_unique_keys(&args.goal, |item| item.idempotency_key.as_deref(), "goal")?;
    let derive_key = parse_idempotency_key(
        args.derive
            .as_ref()
            .and_then(|item| item.idempotency_key.as_deref()),
    )?;
    let bind = parse_bind(
        &args.bind,
        args.remember.len(),
        args.derive.is_some(),
        args.stance.len(),
        args.goal.len(),
    )?;
    let (space, authz) =
        super::memory_spaces::resolve_space_for_write(&ctx, args.space.as_deref())?;
    let engine = ctx.engine();
    let mut uow = engine.unit_of_work(&authz).await?;
    // `Proxiima.Admission.episodeOrder`.
    let write_act = uow
        .ingest_fact(FactWrite::new(
            space.owner,
            "core/episode-commit",
            &WriteActV1 {
                episode_id: uuid::Uuid::now_v7(),
            },
        ))
        .await?;
    let act_id = write_act.memory_id;
    let mut write = EpisodeWrite {
        ctx: &ctx,
        uow,
        bind: &bind,
        owner: space.owner,
        space: args.space.as_deref(),
        act_id,
        slots: EpisodeSlots::default(),
        bound: Vec::new(),
    };
    write.write_remembered(remembered).await?;
    let derived = match args.derive.as_ref() {
        Some(item) => Some(write.write_derive(item, derive_key).await?),
        None => None,
    };
    write.write_stances(&args.stance).await?;
    let goals = write.write_goals(goals).await?;
    let (slots, bound) = write.commit().await?;
    Ok(EpisodeCommitOutput {
        write_act: write_act.memory_id.into_inner().to_string(),
        remembered: slots.remember.into_iter().map(|slot| slot.handle).collect(),
        derived,
        stances: slots.stance.into_iter().map(|slot| slot.handle).collect(),
        goals,
        bound,
        forgotten: slots.forgotten,
        replayed: slots.replayed,
        superseded: slots.superseded,
        owner: space.owner.into_inner(),
    })
}

fn validate_episode_shape(args: &EpisodeCommitArgs) -> Result<(), ToolError> {
    if args.remember.is_empty()
        && args.derive.is_none()
        && args.stance.is_empty()
        && args.goal.is_empty()
    {
        return Err(ToolError::InvalidInput(
            "episode_commit requires at least one remember, derive, stance, or goal item".into(),
        ));
    }
    if args.remember.len() > MAX_REMEMBER {
        return Err(ToolError::InvalidInput(format!(
            "at most {MAX_REMEMBER} remember items"
        )));
    }
    if args.stance.len() > MAX_STANCE {
        return Err(ToolError::InvalidInput(format!(
            "at most {MAX_STANCE} stance items"
        )));
    }
    if args.goal.len() > MAX_GOAL {
        return Err(ToolError::InvalidInput(format!(
            "at most {MAX_GOAL} goal items"
        )));
    }
    if args.bind.len() > MAX_BIND {
        return Err(ToolError::InvalidInput(format!(
            "at most {MAX_BIND} bind keys"
        )));
    }
    Ok(())
}

impl EpisodeWrite<'_> {
    async fn write_remembered(
        &mut self,
        items: Vec<(&EpisodeRememberItem, Option<IdempotencyKey>)>,
    ) -> Result<(), ToolError> {
        let bind = self.bind;
        let ctx = self.ctx;
        for (idx, (item, idempotency_key)) in items.into_iter().enumerate() {
            let note = remember::parse_note_write(
                ctx,
                NoteWriteInput {
                    title: &item.title,
                    body: &item.body,
                    tags: item.tags.clone(),
                    idempotency_key,
                    supersedes: parse_revised_version(item.supersedes.as_deref(), item.if_head)?,
                    citation: None,
                    space: self.space,
                    observed_at: None,
                    language: None,
                },
            )?;
            let pin = bind.remember.contains(&idx);
            // A bound item accepts no replay, so its refusal stands.
            let request = note.request.clone().filter(|_| !pin);
            let (id, replayed, forgotten, displaced) = match self.write_note(idx, note, pin).await {
                Ok(outcome) => (
                    outcome.memory_id,
                    outcome.idempotent_replay,
                    outcome.forgotten,
                    outcome.displaced,
                ),
                Err(refusal) => {
                    let replay = self
                        .uow
                        .replay_or(&self.owner, MemoryKind::Fact, request.as_ref(), refusal)
                        .await?;
                    (replay.memory_id, true, replay.forgotten, None)
                }
            };
            reject_bound_replay(pin, replayed, "remember")?;
            let handle = id.into_inner().to_string();
            self.slots.admitted(&handle, replayed, forgotten, displaced);
            if pin {
                self.bound.push(handle.clone());
            }
            self.slots.remember.push(Slot {
                id,
                handle,
                class: MemoryKind::Fact,
            });
        }
        Ok(())
    }

    async fn write_note(
        &mut self,
        idx: usize,
        note: remember::ParsedNote<'_>,
        pin: bool,
    ) -> Result<crate::FactIngestOutcome, ToolError> {
        let prepared = remember::prepare_note_write(self.ctx, note).await?;
        // The typed append reuses the prepared note's identity and source.
        let draft = &prepared.draft;
        let payload = prepared.payload.clone();
        let mut spec = crate::FactWrite::new(self.owner, remember::SOURCE_ID, &payload);
        if let Some(handle) = draft.handle {
            spec = spec.handle(crate::SeriesHandle::new(handle));
        }
        spec = spec.requiring_head(prepared.required_head);
        if let Some(request) = draft.request.clone() {
            spec = spec.request_key(request);
        }
        if pin {
            spec = spec.refs([self.act_id]);
        }
        self.uow
            .ingest_fact(spec)
            .await
            .map_err(|err| match self.slots.revised_earlier(&err) {
                Some(earlier) => ToolError::InvalidInput(format!(
                    "remember:{idx} sets if_head on a series that remember:{earlier} revises in this call; revise a series once per call, or leave if_head out"
                )),
                None => map_bound_fact_error(err, "remember", pin),
            })
    }

    async fn write_derive(
        &mut self,
        item: &EpisodeDeriveItem,
        idempotency_key: Option<IdempotencyKey>,
    ) -> Result<String, ToolError> {
        let ctx = self.ctx;
        let pin = self.bind.derive;
        let kind = DerivedKind::Abstraction;
        let authored = derive::authored_derivation(
            ctx,
            derive::DerivationFields {
                title: &item.title,
                body: &item.body,
                tags: &item.tags,
                model_id: item.model_id.as_deref(),
                idempotency_key,
            },
        )?;
        if item.source_handles.len() > MAX_SOURCE_HANDLES {
            return Err(ToolError::InvalidInput(format!(
                "source_handles must contain at most {MAX_SOURCE_HANDLES} handles"
            )));
        }
        let supersedes = parse_revised_version(item.supersedes.as_deref(), item.if_head)?;
        // The request names the sources and reads none of them.
        let named = item
            .source_handles
            .iter()
            .map(|handle| {
                Ok(match resolve_local_slot(&self.slots, handle)? {
                    Some(slot) => slot.id,
                    None => MemoryId::new(crate::catalog::parse_wire_uuid(handle)?),
                })
            })
            .collect::<Result<Vec<_>, ToolError>>()?;
        let request = derive::derive_request_key(kind, &authored, &named, &[], supersedes, &[])?;
        // A bound item accepts no replay, so its refusal stands.
        let asked = (authored.idempotency_key.is_some() && !pin).then(|| request.clone());
        let written = self
            .write_abstraction(item, authored, supersedes, request)
            .await;
        let outcome = match written {
            Ok(outcome) => outcome,
            Err(refusal) => {
                self.uow
                    .replay_or(
                        &self.owner,
                        MemoryKind::Abstraction,
                        asked.as_ref(),
                        refusal,
                    )
                    .await?
            }
        };
        reject_bound_replay(pin, outcome.idempotent_replay, "derive")?;
        let handle = outcome.memory_id.into_inner().to_string();
        self.slots.admitted(
            &handle,
            outcome.idempotent_replay,
            outcome.forgotten,
            outcome.displaced,
        );
        if pin {
            self.bound.push(handle.clone());
        }
        self.slots.derive = Some(Slot {
            id: outcome.memory_id,
            handle: handle.clone(),
            class: MemoryKind::Abstraction,
        });
        Ok(handle)
    }

    /// Read what the derive item names, then admit it.
    async fn write_abstraction(
        &mut self,
        item: &EpisodeDeriveItem,
        authored: derive::AuthoredDerivation,
        supersedes: Option<crate::RevisedVersion>,
        request: crate::RequestKey,
    ) -> Result<crate::DerivedMemoryOutcome, ToolError> {
        let ctx = self.ctx;
        let owner = self.owner;
        let pin = self.bind.derive;
        let kind = DerivedKind::Abstraction;
        let sources = dedup_resolved(
            &item.source_handles,
            MAX_SOURCE_HANDLES,
            "source_handles",
            "source_handles must be nonempty for operator derivation",
            |handle| Box::pin(resolve_memory_source(ctx, &self.slots, handle)),
        )
        .await?;
        let lexical_language = crate::lexical_language::resolve_lexical_language(
            item.language.as_deref(),
            &format!("{}\n{}", authored.title, authored.body),
        )
        .map_err(|err| ToolError::InvalidInput(err.to_string()))?;
        let origins = sources.iter().map(|(id, _class)| *id).collect::<Vec<_>>();
        let supersedes = derive::resolve_supersedes(
            ctx,
            kind,
            authored
                .idempotency_key
                .as_ref()
                .map(IdempotencyKey::as_str),
            supersedes,
        )
        .await?;
        let derive::DerivationPlan {
            memory_id,
            sidecar,
            authored,
        } = derive::plan_derivation(ctx, owner.into_inner(), kind, authored, &sources, &request)?;
        let extra_refs = pin.then_some(self.act_id).into_iter().collect::<Vec<_>>();
        let identity = DerivationIdentity::new(
            core_derive_operator_id(kind),
            core_derive_input_contract_id(kind),
        );
        let target = supersedes.map_or(
            crate::MemoryTarget::Series(SeriesHandle::new(memory_id.into_inner())),
            crate::MemoryTarget::from,
        );
        self.uow
            .derive_memory(
                DerivedMemory::abstraction(
                    target,
                    owner,
                    authored.body.clone(),
                    sidecar,
                    origins,
                    identity,
                )?
                .refs(extra_refs)
                .lexical_language(lexical_language)
                .request_key(request),
            )
            .await
            .map_err(|err| map_bound_derived_error(err, "derive", pin))
    }

    async fn write_stances(&mut self, items: &[EpisodeStanceItem]) -> Result<(), ToolError> {
        let ctx = self.ctx;
        let owner = self.owner;
        let bind = self.bind;
        let act_id = self.act_id;
        for (idx, item) in items.iter().enumerate() {
            let claim = validate_trimmed_len("claim", &item.claim, MAX_CLAIM_CHARS)?.to_string();
            let confidence = InterpretationConfidence::try_from(i16::from(item.confidence))
                .map_err(|err| ToolError::InvalidInput(err.to_string()))?;
            // Each episode interpretation needs a local subject.
            if item.subjects.is_empty() {
                return Err(ToolError::InvalidInput(
                    "an interpretation must be about at least one memory".into(),
                ));
            }
            if item.subjects.len() > MAX_SUBJECTS {
                return Err(ToolError::InvalidInput(format!(
                    "subjects must contain at most {MAX_SUBJECTS} handles"
                )));
            }
            let model_id = ctx.operator_label(item.model_id.as_deref())?;
            let subjects = dedup_resolved(
                &item.subjects,
                MAX_SUBJECTS,
                "subjects",
                "an interpretation must be about at least one memory",
                |handle| Box::pin(resolve_stance_subject(ctx, &self.slots, handle)),
            )
            .await?;
            let memory_id = MemoryId::new(interpretation_memory_id(
                owner.into_inner(),
                &model_id,
                &claim,
                confidence,
                &subjects,
            ));
            reject_self_subject(memory_id, &subjects)?;
            let payload = InterpretationV1 {
                claim: claim.clone(),
                confidence,
                subjects,
                model_id: model_id.clone(),
                client_name: ctx.caller().client_name.clone(),
                client_version: ctx.caller().client_version.clone(),
            };
            let pin = bind.stance.contains(&idx);
            let extra_refs = pin.then_some(act_id).into_iter().collect::<Vec<_>>();
            let outcome = self
                .uow
                .derive_memory(
                    DerivedMemory::interpretation(
                        crate::MemoryTarget::Series(SeriesHandle::new(memory_id.into_inner())),
                        owner,
                        claim,
                        payload,
                    )
                    .refs(extra_refs)
                    .lexical_language(crate::lexical_language::LEXICAL_LANGUAGE_DEPLOYMENT_DEFAULT),
                )
                .await
                .map_err(|err| map_bound_derived_error(err, "stance", pin))?;
            reject_bound_replay(pin, outcome.idempotent_replay, "stance")?;
            let handle = outcome.memory_id.into_inner().to_string();
            self.slots.admitted(
                &handle,
                outcome.idempotent_replay,
                outcome.forgotten,
                outcome.displaced,
            );
            if pin {
                self.bound.push(handle.clone());
            }
            self.slots.stance.push(Slot {
                id: outcome.memory_id,
                handle,
                class: MemoryKind::Perspective,
            });
        }
        Ok(())
    }

    async fn write_goals(
        &mut self,
        items: Vec<(&EpisodeGoalItem, Option<IdempotencyKey>)>,
    ) -> Result<Vec<String>, ToolError> {
        let ctx = self.ctx;
        let owner = self.owner;
        let bind = self.bind;
        let act_id = self.act_id;
        let mut goals = Vec::new();
        for (idx, (item, key)) in items.into_iter().enumerate() {
            let payload = encode_goal_payload(ctx, item.payload.clone())?;
            let (evidence, names_another_store) =
                local_goal_evidence(ctx, &self.slots, &item.evidence)?;
            let motivated_by = resolve_goal_motivations(ctx, &self.slots, &item.motivated_by)?;
            let topology = |evidence| {
                GoalTopologyWrite::new(motivated_by.clone(), Vec::new(), evidence)
                    .map_err(ToolError::from)
            };
            let request_id = match key {
                Some(key) => key,
                None => IdempotencyKey::generated("episode_goal").map_err(ToolError::Other)?,
            };
            let pin = bind.goal.contains(&idx);
            let write_act_t = pin.then_some(act_id);
            let mut request = GoalCreatePayloadWriteRequest {
                owner,
                topology: topology(evidence)?,
                payload,
                request_id,
                authorship: OPERATOR_AUTHORSHIP,
                author_self_perspective_id: ctx.caller_self_perspective(),
            };
            // `Proxiima.Goals.requestReplay`: evidence of another store is
            // read at its source only for a goal that has not committed.
            let replay = if names_another_store {
                self.uow
                    .goal_create_replay(&request, write_act_t)
                    .await
                    .map_err(|err| map_bound_fact_error(err, "goal", pin))?
            } else {
                None
            };
            let outcome = if let Some(replay) = replay {
                replay
            } else {
                if names_another_store {
                    request.topology =
                        topology(resolve_goal_evidence(ctx, &self.slots, &item.evidence).await?)?;
                }
                self.uow
                    .create_goal_from_payload_write(request, write_act_t)
                    .await
                    .map_err(|err| map_bound_fact_error(err, "goal", pin))?
            };
            reject_bound_replay(pin, outcome.idempotent_replay, "goal")?;
            let handle = outcome.goal_id.into_inner().to_string();
            self.slots
                .admitted(&handle, outcome.idempotent_replay, false, None);
            if pin {
                self.bound.push(handle.clone());
            }
            goals.push(handle);
        }
        Ok(goals)
    }

    /// Commit the transaction and hand back the minted slots and the
    /// bound-handle ledger, in write order.
    async fn commit(self) -> Result<(EpisodeSlots, Vec<String>), ToolError> {
        self.uow.commit().await?;
        Ok((self.slots, self.bound))
    }
}

/// The refusal for a bound write that came back as a replay of an existing
/// `noun` (row or memory): a replay cannot pin this write-act.
fn bound_replay_refusal(kind: &str, noun: &str) -> ToolError {
    ToolError::InvalidInput(format!(
        "bound {kind} replayed an existing {noun}; bind requires a new admission that pins this write-act"
    ))
}

fn reject_bound_replay(pin: bool, replay: bool, kind: &str) -> Result<(), ToolError> {
    // `Proxiima.Admission.acceptEpisodeItem`.
    if pin && replay {
        return Err(bound_replay_refusal(kind, "row"));
    }
    Ok(())
}

fn map_bound_fact_error(err: crate::error::ProtocolError, kind: &str, pin: bool) -> ToolError {
    if pin && err.code == ErrorCode::IdempotencyConflict {
        return bound_replay_refusal(kind, "row");
    }
    ToolError::from(err)
}

fn map_bound_derived_error(err: crate::error::ProtocolError, kind: &str, pin: bool) -> ToolError {
    if pin && err.code == ErrorCode::IdempotencyConflict {
        return bound_replay_refusal(kind, "memory");
    }
    ToolError::from(err)
}

async fn resolve_memory_source(
    ctx: &ToolCtx,
    slots: &EpisodeSlots,
    handle: &str,
) -> Result<(MemoryId, MemoryKind), ToolError> {
    if let Some(slot) = resolve_local_slot(slots, handle)? {
        return Ok((slot.id, slot.class));
    }
    derive::resolve_source_memory(ctx, handle).await
}

async fn resolve_stance_subject(
    ctx: &ToolCtx,
    slots: &EpisodeSlots,
    handle: &str,
) -> Result<(MemoryId, MemoryKind), ToolError> {
    if let Some(slot) = resolve_local_slot(slots, handle)? {
        return Ok((slot.id, slot.class));
    }
    interpret::resolve_subject(ctx, handle).await
}

/// The named evidence as local refs, and whether any names another store
/// (`Proxiima.Goals.requestReplay`). Earlier slots already carry their kind.
fn local_goal_evidence(
    ctx: &ToolCtx,
    slots: &EpisodeSlots,
    evidence: &[String],
) -> Result<(Vec<GoalEvidenceRef>, bool), ToolError> {
    let store_number = ctx.engine().store_number();
    let mut resolved = Vec::with_capacity(evidence.len());
    let mut names_another_store = false;
    for handle in evidence {
        let id = match resolve_local_slot(slots, handle)? {
            Some(slot) => slot_evidence(slot)?,
            None => ctx.resolve_memory(handle)?,
        };
        names_another_store |= crate::memory_store_number(id.into_inner()) != store_number;
        resolved.push(GoalEvidenceRef::new(id));
    }
    Ok((resolved, names_another_store))
}

/// Earlier slots already carry their kind. Storage checks that the target is still live.
async fn resolve_goal_evidence(
    ctx: &ToolCtx,
    slots: &EpisodeSlots,
    evidence: &[String],
) -> Result<Vec<GoalEvidenceRef>, ToolError> {
    let mut resolved = Vec::with_capacity(evidence.len());
    for handle in evidence {
        if let Some(slot) = resolve_local_slot(slots, handle)? {
            resolved.push(GoalEvidenceRef::new(slot_evidence(slot)?));
        } else {
            resolved.extend(
                super::goal::resolve_goal_evidence_handles(ctx, std::slice::from_ref(handle))
                    .await?,
            );
        }
    }
    Ok(resolved)
}

fn slot_evidence(slot: &Slot) -> Result<MemoryId, ToolError> {
    // A forgotten replay slot needs no case here: storage refuses it as
    // Goal evidence that is not there.
    match slot.class {
        MemoryKind::Fact | MemoryKind::Abstraction => Ok(slot.id),
        MemoryKind::Perspective => Err(ToolError::InvalidInput(
            "Goal evidence must reference a Fact or Abstraction".into(),
        )),
    }
}

fn resolve_goal_motivations(
    ctx: &ToolCtx,
    slots: &EpisodeSlots,
    handles: &[String],
) -> Result<Vec<GoalMotivationRef>, ToolError> {
    handles
        .iter()
        .map(|handle| {
            if let Some(slot) = resolve_local_slot(slots, handle)? {
                if slot.class != MemoryKind::Perspective {
                    return Err(ToolError::InvalidInput(
                        "motivated_by must name a Perspective".into(),
                    ));
                }
                return Ok(GoalMotivationRef::perspective(slot.id));
            }
            ctx.resolve_memory(handle)
                .map(GoalMotivationRef::perspective)
        })
        .collect()
}

fn resolve_local_slot<'a>(
    slots: &'a EpisodeSlots,
    handle: &str,
) -> Result<Option<&'a Slot>, ToolError> {
    // `Proxiima.Admission.localMemorySlot`.
    match EpisodeKey::parse(handle) {
        Ok(EpisodeKey::Remember(idx)) => {
            slots.remember.get(idx).map(Some).ok_or_else(|| {
                ToolError::InvalidInput(format!("local key {handle} is out of range"))
            })
        }
        Ok(EpisodeKey::Derive) => slots
            .derive
            .as_ref()
            .map(Some)
            .ok_or_else(|| ToolError::InvalidInput("local key derive is out of range".into())),
        Ok(EpisodeKey::Stance(idx)) => {
            slots.stance.get(idx).map(Some).ok_or_else(|| {
                ToolError::InvalidInput(format!("local key {handle} is out of range"))
            })
        }
        Ok(EpisodeKey::Goal(_)) => Err(ToolError::InvalidInput(
            "goal:<index> is not a memory handle".into(),
        )),
        Err(EpisodeKeyParseError::NotIndex) => {
            if handle.starts_with("goal:") {
                Err(ToolError::InvalidInput(
                    "goal:<index> is not a memory handle".into(),
                ))
            } else if handle.starts_with("remember:") {
                Err(ToolError::InvalidInput(format!(
                    "local key {handle} is not remember:<index>"
                )))
            } else {
                Err(ToolError::InvalidInput(format!(
                    "local key {handle} is not stance:<index>"
                )))
            }
        }
        Err(EpisodeKeyParseError::Unknown) => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        EpisodeSlots, Slot, map_bound_derived_error, map_bound_fact_error, reject_bound_replay,
        resolve_local_slot,
    };
    use crate::ReplayDrift;
    use crate::ToolError;
    use crate::error::ProtocolError;

    #[test]
    fn bound_items_match_ledger_vectors() {
        #[derive(serde::Deserialize)]
        struct Vector {
            #[serde(rename = "in")]
            input: [bool; 2],
            out: bool,
        }
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../../../tests/ledger_vectors.json")).unwrap();
        let rows: Vec<Vector> =
            serde_json::from_value(vectors["Proxiima.Admission.acceptEpisodeItem"].clone())
                .unwrap();
        assert_eq!(rows.len(), 4);
        for Vector {
            input: [bound, replayed],
            out,
        } in rows
        {
            assert_eq!(reject_bound_replay(bound, replayed, "memory").is_ok(), out);
        }
    }

    #[test]
    fn local_slot_reads_match_ledger_vectors() {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../../../tests/ledger_vectors.json")).unwrap();
        let rows = vectors["Proxiima.Admission.localMemorySlot"]
            .as_array()
            .unwrap();
        assert_eq!(rows.len(), 8);
        for row in rows {
            let name = row["in"][0].as_str().unwrap();
            let written = row["in"][1].as_bool().unwrap();
            let mut slots = EpisodeSlots::default();
            let slot = |class| Slot {
                id: crate::MemoryId::new(uuid::Uuid::nil()),
                handle: "slot".into(),
                class,
            };
            let key = match name {
                "remember" => {
                    slots
                        .remember
                        .extend(written.then(|| slot(crate::MemoryKind::Fact)));
                    "remember:0"
                }
                "derive" => {
                    slots.derive = written.then(|| slot(crate::MemoryKind::Abstraction));
                    "derive"
                }
                "stance" => {
                    slots
                        .stance
                        .extend(written.then(|| slot(crate::MemoryKind::Perspective)));
                    "stance:0"
                }
                "goal" => "goal:0",
                _ => panic!("unknown slot {name}"),
            };
            assert_eq!(
                resolve_local_slot(&slots, key).is_ok_and(|slot| slot.is_some()),
                row["out"].as_bool().unwrap(),
                "{key}, written={written}",
            );
        }
    }

    /// Every drift a replay can show is, for a bound write, the refusal to
    /// replay; unbound, the idempotency conflict passes through.
    #[test]
    fn a_bound_write_refuses_any_changed_replay_by_its_code() {
        for drift in [
            ReplayDrift::FactRefs,
            ReplayDrift::DerivedRefs,
            ReplayDrift::DerivedIndexRows,
            ReplayDrift::DerivedExternalEdges,
        ] {
            let err = ProtocolError::replay_changed(drift);
            assert!(matches!(
                map_bound_fact_error(err.clone(), "remember", true),
                ToolError::InvalidInput(_)
            ));
            assert!(matches!(
                map_bound_derived_error(err.clone(), "derive", true),
                ToolError::InvalidInput(_)
            ));
            assert!(matches!(
                map_bound_fact_error(err, "remember", false),
                ToolError::Protocol(_)
            ));
        }
    }
}
