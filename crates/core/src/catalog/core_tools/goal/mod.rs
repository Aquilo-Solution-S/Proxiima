use crate::catalog::validate_trimmed_len;
use crate::catalog::{ActionArgSpec, CoreActionMeta, OwnerNeed, ToolAnswer, ToolAudience};
use crate::catalog::{Replay, ToolEffect};
use crate::engine::{
    GoalCreatePayloadWriteRequest, GoalDecomposeRequest, GoalMarkAchievedRequest,
    GoalModifyRequest, GoalTransitionRequest,
};
use crate::protocol::{action as protocol_action, tool as protocol_tool};
use crate::verbs::goal_write::{
    ChildGoalDraft, ChildGoalDrafts, GoalAuthorship, GoalEvidenceRef, GoalMotivationRef,
    GoalPayloadWrite, GoalTopologyWrite, GoalTransitionKind, GoalWriteOutcome, IdempotencyKey,
    MAX_GOAL_TEXT_CHARS, MAX_GOAL_TITLE_CHARS, SystemOrigin,
};
use crate::verbs::schema::PayloadKind;
use crate::{
    GoalHandle, GoalNote, GoalPrerequisites, MAX_GOAL_NOTE_CHARS, MAX_GOAL_PAUSE_REASON_CHARS,
    PauseReason, PendingWork, SchemaId, SchemaVersion,
    storage_ports::{RepeatedGoalEdit, StoredGoal},
};
use crate::{Tool, ToolCtx, ToolError};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

const MAX_CHILD_GOALS: usize = ChildGoalDrafts::MAX;
const DECOMPOSE_CHILD_PREFIX: &str = crate::ledger!(Proxiima.Goals.decomposeChildPrefix);
const DECOMPOSE_ROOT_KEY_MAX: usize = crate::ledger!(Proxiima.Goals.decomposeRootKeyMax);

const _: () = {
    let index_digits = match (MAX_CHILD_GOALS - 1).checked_ilog10() {
        Some(exponent) => exponent as usize + 1,
        None => 1,
    };
    assert!(
        DECOMPOSE_ROOT_KEY_MAX
            == IdempotencyKey::MAX_CHARS - (DECOMPOSE_CHILD_PREFIX.len() + 2 + index_digits)
    );
};

// One description per field every action shares, so the rendered schema
// carries one line per field instead of one per action; the per-action
// teaching is in `proxiima://how-to`.
const GOAL_DOC: &str =
    "The Goal's UUID from any answer. A new change or split refuses that of an older version.";
const WORK_MEMORY_DOC: &str =
    "Memory UUID: publish takes that exact version, bind_work its series.";
const EVIDENCE_DOC: &str =
    "Fact or Abstraction UUIDs; modify: omit keeps the links, `[]` removes them.";
const MOTIVATED_BY_DOC: &str =
    "Perspective version UUIDs; modify: omit keeps the links, `[]` removes them.";
const SPACE_DOC: &str = "Space key; omit for the default.";
const PREREQUISITES_DOC: &str =
    "Goal UUIDs to be Achieved before `start`. Modify keeps them if omitted and `[]` clears them.";
const FOLLOWS_DOC: &str = "Achieved Goal UUID to follow up. Every version keeps it. It starts, grants or reopens nothing.";

const SCHEMA_ID_DOC: &str = "E.g. `core/simple-text-v1`.";
const SCHEMA_VERSION_DOC: &str = "Default: the registered one.";
const BODY_DOC: &str = "Payload; default `{}`; modify replaces it whole.";

fn title_doc() -> String {
    format!("1-{MAX_GOAL_TITLE_CHARS} trimmed chars.")
}

fn text_doc() -> String {
    format!("1-{MAX_GOAL_TEXT_CHARS} trimmed chars.")
}

fn reason_doc(max: usize) -> String {
    format!(
        "Stored with this change. {} Required for pause. Not evidence.",
        super::memory::trimmed_doc(max)
    )
}

fn idempotency_key_doc() -> String {
    format!(
        "1-{} chars; decompose: at most {DECOMPOSE_ROOT_KEY_MAX} chars.",
        IdempotencyKey::MAX_CHARS
    )
}

const CORE_GOAL_PRODUCES_SCHEMA_IDS: &[&str] = &[];
pub const CORE_GOAL_ACTIONS: &[CoreActionMeta] = &[
    CoreActionMeta {
        tool: CoreGoalTool::NAME,
        action: "set",
        scope_key: protocol_action::CORE_GOAL_SET,
        produces_schema_ids: &[],
    },
    CoreActionMeta {
        tool: CoreGoalTool::NAME,
        action: "start",
        scope_key: protocol_action::CORE_GOAL_START,
        produces_schema_ids: &[],
    },
    CoreActionMeta {
        tool: CoreGoalTool::NAME,
        action: "release",
        scope_key: protocol_action::CORE_GOAL_RELEASE,
        produces_schema_ids: &[],
    },
    CoreActionMeta {
        tool: CoreGoalTool::NAME,
        action: "pause",
        scope_key: protocol_action::CORE_GOAL_PAUSE,
        produces_schema_ids: &[],
    },
    CoreActionMeta {
        tool: CoreGoalTool::NAME,
        action: "resume",
        scope_key: protocol_action::CORE_GOAL_RESUME,
        produces_schema_ids: &[],
    },
    CoreActionMeta {
        tool: CoreGoalTool::NAME,
        action: "abandon",
        scope_key: protocol_action::CORE_GOAL_ABANDON,
        produces_schema_ids: &[],
    },
    CoreActionMeta {
        tool: CoreGoalTool::NAME,
        action: "modify",
        scope_key: protocol_action::CORE_GOAL_MODIFY,
        produces_schema_ids: &[],
    },
    CoreActionMeta {
        tool: CoreGoalTool::NAME,
        action: "mark_achieved",
        scope_key: protocol_action::CORE_GOAL_MARK_ACHIEVED,
        produces_schema_ids: &[],
    },
    CoreActionMeta {
        tool: CoreGoalTool::NAME,
        action: "decompose",
        scope_key: protocol_action::CORE_GOAL_DECOMPOSE,
        produces_schema_ids: &[],
    },
    CoreActionMeta {
        tool: CoreGoalTool::NAME,
        action: "grant_access",
        scope_key: protocol_action::CORE_GOAL_GRANT_ACCESS,
        produces_schema_ids: &[],
    },
    CoreActionMeta {
        tool: CoreGoalTool::NAME,
        action: "revoke_access",
        scope_key: protocol_action::CORE_GOAL_REVOKE_ACCESS,
        produces_schema_ids: &[],
    },
    CoreActionMeta {
        tool: CoreGoalTool::NAME,
        action: "publish",
        scope_key: protocol_action::CORE_GOAL_PUBLISH,
        produces_schema_ids: &[],
    },
    CoreActionMeta {
        tool: CoreGoalTool::NAME,
        action: "unpublish",
        scope_key: protocol_action::CORE_GOAL_UNPUBLISH,
        produces_schema_ids: &[],
    },
    CoreActionMeta {
        tool: CoreGoalTool::NAME,
        action: "bind_work",
        scope_key: protocol_action::CORE_GOAL_BIND_WORK,
        produces_schema_ids: &[],
    },
    CoreActionMeta {
        tool: CoreGoalTool::NAME,
        action: "unbind_work",
        scope_key: protocol_action::CORE_GOAL_UNBIND_WORK,
        produces_schema_ids: &[],
    },
];

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GoalAccessArgs {
    #[schemars(description = GOAL_DOC)]
    pub goal: String,
    /// Person or group UUID.
    pub subject: String,
    /// Memory kind the guest reads.
    pub read_ceiling: crate::AccessCeiling,
    /// Memory kind the guest writes.
    pub write_ceiling: crate::AccessCeiling,
    /// The guest edits the Goal.
    #[serde(default)]
    pub works_goals: bool,
    /// The guest may change grants; refused for a group grant.
    #[serde(default)]
    pub manage: bool,
    /// Grant end.
    pub expires_at: Option<std::time::SystemTime>,
}
#[derive(Debug, Deserialize, JsonSchema)]
pub struct GoalSubjectArgs {
    #[schemars(description = GOAL_DOC)]
    pub goal: String,
    /// Person or group UUID.
    pub subject: String,
}
#[derive(Debug, Deserialize, JsonSchema)]
pub struct GoalPublicationArgs {
    #[schemars(description = GOAL_DOC)]
    pub goal: String,
    #[schemars(description = WORK_MEMORY_DOC)]
    pub memory: String,
    /// Read or Fork.
    pub permitted_use: crate::PublicationUse,
}
#[derive(Debug, Deserialize, JsonSchema)]
pub struct GoalWorkArgs {
    #[schemars(description = GOAL_DOC)]
    pub goal: String,
    #[schemars(description = WORK_MEMORY_DOC)]
    pub memory: String,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct GoalCollaborationOutput {
    pub action: String,
    pub goal_handle: String,
    pub subject: Option<String>,
    pub memory_id: Option<String>,
    pub series: Option<String>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct GoalPayloadArgs {
    #[schemars(description = SCHEMA_ID_DOC)]
    pub schema_id: String,
    #[schemars(description = SCHEMA_VERSION_DOC)]
    pub schema_version: Option<u32>,
    #[schemars(length(max = MAX_GOAL_TITLE_CHARS), description = title_doc())]
    pub title: String,
    #[schemars(length(max = MAX_GOAL_TEXT_CHARS), description = text_doc())]
    pub text: String,
    #[serde(default = "default_empty_object")]
    #[schemars(
        with = "std::collections::BTreeMap<String, serde_json::Value>",
        description = BODY_DOC
    )]
    pub body: serde_json::Value,
}

fn default_empty_object() -> serde_json::Value {
    serde_json::Value::Object(serde_json::Map::new())
}

/// The payload fields a modify names. The Goal keeps the others.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct GoalPayloadChange {
    #[schemars(description = SCHEMA_ID_DOC)]
    pub schema_id: Option<String>,
    #[schemars(description = SCHEMA_VERSION_DOC)]
    pub schema_version: Option<u32>,
    #[schemars(length(max = MAX_GOAL_TITLE_CHARS), description = title_doc())]
    pub title: Option<String>,
    #[schemars(length(max = MAX_GOAL_TEXT_CHARS), description = text_doc())]
    pub text: Option<String>,
    #[schemars(
        with = "Option<std::collections::BTreeMap<String, serde_json::Value>>",
        description = BODY_DOC
    )]
    pub body: Option<serde_json::Value>,
}

impl GoalPayloadChange {
    const fn names_none(&self) -> bool {
        matches!(
            self,
            Self {
                schema_id: None,
                schema_version: None,
                title: None,
                text: None,
                body: None,
            }
        )
    }

    /// The whole payload of the next version: what this names, and the rest
    /// from the version it changes. A body is never kept in silence, because a
    /// Goal read does not show it.
    fn onto(self, ctx: &ToolCtx, version: StoredGoal) -> Result<GoalPayloadArgs, ToolError> {
        let schema_id = self.schema_id.map_or(version.schema_id, SchemaId::new);
        let schema_version = goal_schema_version(ctx.registry(), &schema_id, self.schema_version)?;
        let has_body = ctx
            .registry()
            .lookup_payload(&schema_id, schema_version, PayloadKind::Goal)
            .is_some_and(|schema| schema.sidecar_table.is_some());
        if has_body && self.body.is_none() {
            return Err(ToolError::InvalidInput(format!(
                "a modify replaces the body of a {} Goal: send `body` whole",
                schema_id.as_str()
            )));
        }
        let text = self.text.or(version.text).ok_or_else(|| {
            ToolError::InvalidInput("this version stored no text: send `text`".into())
        })?;
        Ok(GoalPayloadArgs {
            schema_id: schema_id.as_str().to_owned(),
            schema_version: Some(schema_version.into_inner()),
            title: self.title.unwrap_or(version.title),
            text,
            body: self.body.unwrap_or_else(default_empty_object),
        })
    }
}

/// The version of a Goal schema a request means: the one it names, else the only
/// one registered. A stored Goal names its schema without a version.
fn goal_schema_version(
    registry: &crate::SpiiceRegistryFrozen,
    schema_id: &SchemaId,
    named: Option<u32>,
) -> Result<SchemaVersion, ToolError> {
    if let Some(named) = named {
        return Ok(SchemaVersion::new(named));
    }
    let mut registered = registry
        .schemas()
        .iter()
        .filter(|schema| schema.kind == PayloadKind::Goal && schema.schema_id == *schema_id)
        .map(|schema| schema.schema_version);
    match (registered.next(), registered.next()) {
        (Some(only), None) => Ok(only),
        (None, _) => Err(ToolError::InvalidInput(format!(
            "unregistered GoalPayload schema {}",
            schema_id.as_str()
        ))),
        (Some(_), Some(_)) => Err(ToolError::InvalidInput(format!(
            "GoalPayload schema {} is registered in several versions: send `schema_version`",
            schema_id.as_str()
        ))),
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GoalSetArgs {
    #[serde(flatten)]
    pub payload: GoalPayloadArgs,
    #[serde(default)]
    #[schemars(description = EVIDENCE_DOC)]
    pub evidence: Vec<String>,
    #[serde(default)]
    #[schemars(description = MOTIVATED_BY_DOC)]
    pub motivated_by: Vec<String>,
    #[serde(default)]
    #[schemars(description = PREREQUISITES_DOC)]
    pub prerequisites: Vec<String>,
    #[serde(default)]
    #[schemars(description = FOLLOWS_DOC)]
    pub follows: Option<String>,
    #[serde(default)]
    #[schemars(description = SPACE_DOC)]
    pub space: Option<String>,
    #[schemars(description = idempotency_key_doc())]
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct GoalWriteOutput {
    pub handle: String,
    pub goal_handle: String,
    /// The owner the Goal version was written in.
    pub owner: uuid::Uuid,
    /// Index rows the write asserted. Not handles: an edge has no id.
    pub edge_count: usize,
    pub idempotent_replay: bool,
    /// Present (true) only on a replay of a Goal that has been forgotten.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub forgotten: bool,
}

#[derive(Debug)]
pub struct CoreGoalTool;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum CoreGoalArgs {
    /// Create a goal.
    Set(GoalSetArgs),
    /// Start a goal.
    Start(GoalLifecycleArgs),
    /// Release a goal.
    Release(GoalLifecycleArgs),
    /// Pause a goal.
    Pause(GoalPauseArgs),
    /// Resume a goal.
    Resume(GoalLifecycleArgs),
    /// Abandon a goal.
    Abandon(GoalAbandonArgs),
    /// Edit a goal.
    Modify(GoalModifyArgs),
    /// Achieve a goal.
    MarkAchieved(GoalMarkAchievedArgs),
    /// Add child Goals.
    Decompose(GoalDecomposeArgs),
    /// Grant access.
    GrantAccess(GoalAccessArgs),
    /// Revoke access.
    RevokeAccess(GoalSubjectArgs),
    /// Publish a memory version.
    Publish(GoalPublicationArgs),
    /// Unpublish a version.
    Unpublish(GoalUnpublishArgs),
    /// Bind a series.
    BindWork(GoalWorkArgs),
    /// Unbind a series.
    UnbindWork(GoalWorkArgs),
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum CoreGoalOutput {
    Write(GoalWriteOutput),
    Decompose(GoalDecomposeOutput),
    Collaboration(GoalCollaborationOutput),
}

impl Tool for CoreGoalTool {
    const OPEN_WORLD: bool = true;
    const NAME: &'static str = protocol_tool::CORE_GOAL;
    const TITLE: &'static str = "Goals";
    const DESCRIPTION: &'static str = "Write Goals: create, decompose, start, release, pause, resume, abandon, modify (only what changes), achieve, share, publish, or bind work (pause needs pending, reason). Read proxiima://goal/{id} or proxiima://goals?include_text=true.";
    const PRODUCES_SCHEMA_IDS: &'static [&'static str] = CORE_GOAL_PRODUCES_SCHEMA_IDS;
    // A Goal command's effect: `Proxiima.Goals.commandEffect`.
    const ACTION_ARG_SPECS: &'static [ActionArgSpec] = &[
        ActionArgSpec {
            action: "set",
            title: "Create a goal",
            allowed_fields: &[
                "schema_id",
                "schema_version",
                "title",
                "text",
                "body",
                "evidence",
                "motivated_by",
                "prerequisites",
                "follows",
                "space",
                "idempotency_key",
            ],
            required_fields: &["schema_id", "title", "text"],
            effect: ToolEffect::Additive(Replay::NonIdempotent),
            audience: ToolAudience::Shared,
            need: OwnerNeed::GoalWork,
            answer: ToolAnswer::Value,
        },
        ActionArgSpec {
            action: "grant_access",
            title: "Grant Goal access",
            allowed_fields: &[
                "goal",
                "subject",
                "read_ceiling",
                "write_ceiling",
                "works_goals",
                "manage",
                "expires_at",
            ],
            required_fields: &["goal", "subject", "read_ceiling", "write_ceiling"],
            effect: ToolEffect::Disclose(Replay::NonIdempotent),
            audience: ToolAudience::Shared,
            need: OwnerNeed::Memory,
            answer: ToolAnswer::Value,
        },
        ActionArgSpec {
            action: "revoke_access",
            title: "Revoke Goal access",
            allowed_fields: &["goal", "subject"],
            required_fields: &["goal", "subject"],
            effect: ToolEffect::Destructive(Replay::NonIdempotent),
            audience: ToolAudience::Shared,
            need: OwnerNeed::Memory,
            answer: ToolAnswer::Value,
        },
        ActionArgSpec {
            action: "publish",
            title: "Publish an exact memory version",
            allowed_fields: &["goal", "memory", "permitted_use"],
            required_fields: &["goal", "memory", "permitted_use"],
            effect: ToolEffect::Disclose(Replay::NonIdempotent),
            audience: ToolAudience::Shared,
            need: OwnerNeed::Memory,
            answer: ToolAnswer::Value,
        },
        ActionArgSpec {
            action: "unpublish",
            title: "Withdraw an exact publication",
            allowed_fields: &["goal", "memory"],
            required_fields: &["goal", "memory"],
            effect: ToolEffect::Destructive(Replay::NonIdempotent),
            audience: ToolAudience::Shared,
            need: OwnerNeed::Memory,
            answer: ToolAnswer::Value,
        },
        ActionArgSpec {
            action: "bind_work",
            title: "Bind a working series",
            allowed_fields: &["goal", "memory"],
            required_fields: &["goal", "memory"],
            effect: ToolEffect::Disclose(Replay::NonIdempotent),
            audience: ToolAudience::Shared,
            need: OwnerNeed::Memory,
            answer: ToolAnswer::Value,
        },
        ActionArgSpec {
            action: "unbind_work",
            title: "Remove a working binding",
            allowed_fields: &["goal", "memory"],
            required_fields: &["goal", "memory"],
            effect: ToolEffect::Destructive(Replay::NonIdempotent),
            audience: ToolAudience::Shared,
            need: OwnerNeed::Memory,
            answer: ToolAnswer::Value,
        },
        ActionArgSpec {
            action: "start",
            title: "Start a goal",
            allowed_fields: &["goal", "space", "idempotency_key"],
            required_fields: &["goal"],
            effect: ToolEffect::Additive(Replay::NonIdempotent),
            audience: ToolAudience::Shared,
            need: OwnerNeed::GoalWork,
            answer: ToolAnswer::Value,
        },
        ActionArgSpec {
            action: "release",
            title: "Release a goal",
            allowed_fields: &["goal", "space", "idempotency_key"],
            required_fields: &["goal"],
            effect: ToolEffect::Additive(Replay::NonIdempotent),
            audience: ToolAudience::Shared,
            need: OwnerNeed::GoalWork,
            answer: ToolAnswer::Value,
        },
        ActionArgSpec {
            action: "pause",
            title: "Pause a goal",
            allowed_fields: &["goal", "pending", "reason", "space", "idempotency_key"],
            required_fields: &["goal", "pending", "reason"],
            effect: ToolEffect::Destructive(Replay::NonIdempotent),
            audience: ToolAudience::Shared,
            need: OwnerNeed::GoalWork,
            answer: ToolAnswer::Value,
        },
        ActionArgSpec {
            action: "resume",
            title: "Resume a goal",
            allowed_fields: &["goal", "space", "idempotency_key"],
            required_fields: &["goal"],
            effect: ToolEffect::Additive(Replay::NonIdempotent),
            audience: ToolAudience::Shared,
            need: OwnerNeed::GoalWork,
            answer: ToolAnswer::Value,
        },
        ActionArgSpec {
            action: "abandon",
            title: "Abandon a goal",
            allowed_fields: &["goal", "pending", "reason", "space", "idempotency_key"],
            required_fields: &["goal"],
            effect: ToolEffect::Destructive(Replay::NonIdempotent),
            audience: ToolAudience::Shared,
            need: OwnerNeed::GoalWork,
            answer: ToolAnswer::Value,
        },
        ActionArgSpec {
            action: "modify",
            title: "Edit a goal",
            allowed_fields: &[
                "goal",
                "schema_id",
                "schema_version",
                "title",
                "text",
                "body",
                "evidence",
                "motivated_by",
                "prerequisites",
                "space",
                "idempotency_key",
            ],
            required_fields: &["goal"],
            effect: ToolEffect::Additive(Replay::NonIdempotent),
            audience: ToolAudience::Shared,
            need: OwnerNeed::GoalWork,
            answer: ToolAnswer::Value,
        },
        ActionArgSpec {
            action: "mark_achieved",
            title: "Mark a goal achieved",
            allowed_fields: &["goal", "evidence", "reason", "space", "idempotency_key"],
            required_fields: &["goal"],
            effect: ToolEffect::Additive(Replay::NonIdempotent),
            audience: ToolAudience::Shared,
            need: OwnerNeed::Memory,
            answer: ToolAnswer::Value,
        },
        ActionArgSpec {
            action: "decompose",
            title: "Break a goal into subgoals",
            allowed_fields: &[
                "goal",
                "children",
                "motivated_by",
                "space",
                "idempotency_key",
            ],
            required_fields: &["goal", "children"],
            effect: ToolEffect::Additive(Replay::NonIdempotent),
            audience: ToolAudience::Shared,
            need: OwnerNeed::Memory,
            answer: ToolAnswer::Value,
        },
    ];
    type Args = CoreGoalArgs;
    type Output = CoreGoalOutput;

    fn call(
        ctx: ToolCtx,
        args: CoreGoalArgs,
    ) -> futures::future::BoxFuture<'static, Result<CoreGoalOutput, ToolError>> {
        Box::pin(async move {
            match args {
                CoreGoalArgs::Set(args) => goal_set(ctx, args).await.map(CoreGoalOutput::Write),
                CoreGoalArgs::Start(args) => goal_transition(
                    ctx,
                    &args.goal,
                    args.space.as_deref(),
                    GoalTransitionKind::Start,
                    args.idempotency_key,
                )
                .await
                .map(CoreGoalOutput::Write),
                CoreGoalArgs::Release(args) => goal_transition(
                    ctx,
                    &args.goal,
                    args.space.as_deref(),
                    GoalTransitionKind::Release,
                    args.idempotency_key,
                )
                .await
                .map(CoreGoalOutput::Write),
                CoreGoalArgs::Pause(args) => goal_transition(
                    ctx,
                    &args.goal,
                    args.space.as_deref(),
                    GoalTransitionKind::Pause {
                        pending: args.pending,
                        reason: args.reason,
                    },
                    args.idempotency_key,
                )
                .await
                .map(CoreGoalOutput::Write),
                CoreGoalArgs::Resume(args) => goal_transition(
                    ctx,
                    &args.goal,
                    args.space.as_deref(),
                    GoalTransitionKind::Resume,
                    args.idempotency_key,
                )
                .await
                .map(CoreGoalOutput::Write),
                CoreGoalArgs::Abandon(args) => goal_transition(
                    ctx,
                    &args.goal,
                    args.space.as_deref(),
                    GoalTransitionKind::Abandon { note: args.reason },
                    args.idempotency_key,
                )
                .await
                .map(CoreGoalOutput::Write),
                CoreGoalArgs::Modify(args) => {
                    goal_modify(ctx, args).await.map(CoreGoalOutput::Write)
                }
                CoreGoalArgs::MarkAchieved(args) => goal_mark_achieved(ctx, args)
                    .await
                    .map(CoreGoalOutput::Write),
                CoreGoalArgs::Decompose(args) => goal_decompose(ctx, args)
                    .await
                    .map(CoreGoalOutput::Decompose),
                CoreGoalArgs::GrantAccess(a) => goal_grant_access(ctx, a)
                    .await
                    .map(CoreGoalOutput::Collaboration),
                CoreGoalArgs::RevokeAccess(a) => goal_revoke_access(ctx, a)
                    .await
                    .map(CoreGoalOutput::Collaboration),
                CoreGoalArgs::Publish(a) => goal_publish(ctx, a)
                    .await
                    .map(CoreGoalOutput::Collaboration),
                CoreGoalArgs::Unpublish(a) => goal_unpublish(ctx, a)
                    .await
                    .map(CoreGoalOutput::Collaboration),
                CoreGoalArgs::BindWork(a) => goal_bind_work(ctx, a)
                    .await
                    .map(CoreGoalOutput::Collaboration),
                CoreGoalArgs::UnbindWork(a) => goal_unbind_work(ctx, a)
                    .await
                    .map(CoreGoalOutput::Collaboration),
            }
        })
    }
}

async fn goal_set(ctx: ToolCtx, args: GoalSetArgs) -> Result<GoalWriteOutput, ToolError> {
    let space = super::memory_spaces::resolve_space_owner(
        &ctx,
        args.space.as_deref(),
        super::memory_spaces::SpaceDefault::Current,
    )?;
    let payload = encode_goal_payload(&ctx, args.payload)?;
    let (named, names_another_store) = local_evidence(&ctx, &args.evidence)?;
    let motivated_by = resolve_goal_motivations(&ctx, &args.motivated_by)?;
    let prerequisites = goal_prerequisites(&ctx, &args.prerequisites).await?;
    let follows = match args.follows.as_deref() {
        Some(goal) => Some(ctx.resolve_goal_series(goal).await?),
        None => None,
    };
    let topology = |evidence| {
        GoalTopologyWrite::new(motivated_by.clone(), Vec::new(), evidence)
            .map(|topology| {
                topology
                    .with_prerequisites(prerequisites.clone())
                    .with_follows(follows)
            })
            .map_err(ToolError::from)
    };
    let request_id = IdempotencyKey::optional_or_generated("goal_set", args.idempotency_key)
        .map_err(ToolError::InvalidInput)?;
    let mut request = GoalCreatePayloadWriteRequest {
        owner: space.owner,
        topology: topology(named)?,
        payload,
        request_id,
        authorship: OPERATOR_AUTHORSHIP,
        author_self_perspective_id: ctx.caller_self_perspective(),
    };
    let engine = ctx.engine();
    // Evidence of another store is read at its source only for a write that
    // has not committed: an exact retry answers its stored result first
    // (`Proxiima.Goals.requestReplay`).
    if names_another_store {
        if let Some(replay) = engine
            .goal_create_replay(ctx.authz(), &request)
            .await
            .map_err(ToolError::from)?
        {
            return Ok(format_goal_write_output(space.owner, &replay));
        }
        request.topology = topology(resolve_goal_evidence_handles(&ctx, &args.evidence).await?)?;
    }
    let outcome = engine
        .create_goal_from_payload_write(ctx.authz(), &request)
        .await
        .map_err(ToolError::from)?;
    Ok(format_goal_write_output(space.owner, &outcome))
}

/// The Goal series a write names as prerequisites; storage admits each
/// against the Goal's own owner (`Proxiima.Goals.prerequisiteDeclarable`).
async fn goal_prerequisites(ctx: &ToolCtx, raw: &[String]) -> Result<GoalPrerequisites, ToolError> {
    GoalPrerequisites::new(ctx.resolve_each_goal_series(raw).await?).map_err(ToolError::from)
}

fn collaboration_subject(raw: &str) -> Result<crate::OwnerId, ToolError> {
    Ok(crate::OwnerId::new(crate::catalog::ids::parse_wire_uuid(
        raw,
    )?))
}

fn collaboration_role(a: &GoalAccessArgs) -> Result<crate::Role, ToolError> {
    let role = crate::Role::new(a.read_ceiling, a.write_ceiling)
        .map_err(|e| ToolError::InvalidInput(e.to_string()))?
        .with_goals(if a.works_goals {
            crate::GoalAccess::Works
        } else {
            crate::GoalAccess::Reads
        });
    Ok(if a.manage { role.managing() } else { role })
}

async fn goal_grant_access(
    ctx: ToolCtx,
    a: GoalAccessArgs,
) -> Result<GoalCollaborationOutput, ToolError> {
    let role = collaboration_role(&a)?;
    let goal = ctx.resolve_goal_series(&a.goal).await?;
    ctx.engine()
        .grant_goal_access(
            ctx.authz(),
            &crate::GoalAudienceGrantInput {
                goal,
                subject: collaboration_subject(&a.subject)?,
                role,
                expires_at: a.expires_at,
            },
        )
        .await
        .map(|()| GoalCollaborationOutput {
            action: "grant_access".into(),
            goal_handle: goal.into_inner().to_string(),
            subject: Some(a.subject),
            memory_id: None,
            series: None,
        })
        .map_err(ToolError::from)
}

async fn goal_revoke_access(
    ctx: ToolCtx,
    a: GoalSubjectArgs,
) -> Result<GoalCollaborationOutput, ToolError> {
    let goal = ctx.resolve_goal_series(&a.goal).await?;
    ctx.engine()
        .revoke_goal_access(ctx.authz(), goal, collaboration_subject(&a.subject)?)
        .await
        .map(|()| GoalCollaborationOutput {
            action: "revoke_access".into(),
            goal_handle: goal.into_inner().to_string(),
            subject: Some(a.subject),
            memory_id: None,
            series: None,
        })
        .map_err(ToolError::from)
}

async fn goal_publish(
    ctx: ToolCtx,
    a: GoalPublicationArgs,
) -> Result<GoalCollaborationOutput, ToolError> {
    let memory = ctx.resolve_memory(&a.memory)?;
    let goal = ctx.resolve_goal_series(&a.goal).await?;
    ctx.engine()
        .publish_to_goal(
            ctx.authz(),
            &crate::GoalPublicationInput {
                goal,
                memory,
                permitted_use: a.permitted_use,
            },
        )
        .await
        .map(|()| GoalCollaborationOutput {
            action: "publish".into(),
            goal_handle: goal.into_inner().to_string(),
            subject: None,
            memory_id: Some(a.memory),
            series: None,
        })
        .map_err(ToolError::from)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GoalUnpublishArgs {
    #[schemars(description = GOAL_DOC)]
    pub goal: String,
    #[schemars(description = WORK_MEMORY_DOC)]
    pub memory: String,
}

async fn goal_unpublish(
    ctx: ToolCtx,
    a: GoalUnpublishArgs,
) -> Result<GoalCollaborationOutput, ToolError> {
    let memory = ctx.resolve_memory(&a.memory)?;
    let goal = ctx.resolve_goal_series(&a.goal).await?;
    ctx.engine()
        .unpublish_from_goal(ctx.authz(), goal, memory)
        .await
        .map(|()| GoalCollaborationOutput {
            action: "unpublish".into(),
            goal_handle: goal.into_inner().to_string(),
            subject: None,
            memory_id: Some(a.memory),
            series: None,
        })
        .map_err(ToolError::from)
}

async fn goal_bind_work(
    ctx: ToolCtx,
    a: GoalWorkArgs,
) -> Result<GoalCollaborationOutput, ToolError> {
    let series = ctx.resolve_memory_series(&a.memory).await?;
    let goal = ctx.resolve_goal_series(&a.goal).await?;
    ctx.engine()
        .bind_goal_work(ctx.authz(), &crate::GoalWorkBindingInput { goal, series })
        .await
        .map(|()| GoalCollaborationOutput {
            action: "bind_work".into(),
            goal_handle: goal.into_inner().to_string(),
            subject: None,
            memory_id: None,
            series: Some(series.into_inner().to_string()),
        })
        .map_err(ToolError::from)
}

async fn goal_unbind_work(
    ctx: ToolCtx,
    a: GoalWorkArgs,
) -> Result<GoalCollaborationOutput, ToolError> {
    let series = ctx.resolve_memory_series(&a.memory).await?;
    let goal = ctx.resolve_goal_series(&a.goal).await?;
    ctx.engine()
        .unbind_goal_work(ctx.authz(), &crate::GoalWorkBindingInput { goal, series })
        .await
        .map(|()| GoalCollaborationOutput {
            action: "unbind_work".into(),
            goal_handle: goal.into_inner().to_string(),
            subject: None,
            memory_id: None,
            series: Some(series.into_inner().to_string()),
        })
        .map_err(ToolError::from)
}

const PENDING_DOC: &str = "Queued work: `keep` (pause only) or `discard`.";

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GoalPauseArgs {
    #[schemars(description = GOAL_DOC)]
    pub goal: String,
    #[schemars(description = PENDING_DOC)]
    pub pending: PendingWork,
    #[schemars(
        with = "String",
        length(min = 1, max = MAX_GOAL_PAUSE_REASON_CHARS),
        description = reason_doc(MAX_GOAL_PAUSE_REASON_CHARS)
    )]
    pub reason: PauseReason,
    #[serde(default)]
    #[schemars(description = SPACE_DOC)]
    pub space: Option<String>,
    #[schemars(description = idempotency_key_doc())]
    pub idempotency_key: Option<String>,
}

/// The one thing that happens to the queued work of an abandoned Goal.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DroppedWork {
    Discard,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GoalAbandonArgs {
    #[schemars(description = GOAL_DOC)]
    pub goal: String,
    /// What a pause must say, agents say here too.
    #[serde(default)]
    #[schemars(with = "PendingWork", description = PENDING_DOC)]
    pub pending: Option<DroppedWork>,
    #[serde(default)]
    #[schemars(
        with = "Option<String>",
        length(min = 1, max = MAX_GOAL_NOTE_CHARS),
        description = reason_doc(MAX_GOAL_NOTE_CHARS)
    )]
    pub reason: Option<GoalNote>,
    #[serde(default)]
    #[schemars(description = SPACE_DOC)]
    pub space: Option<String>,
    #[schemars(description = idempotency_key_doc())]
    pub idempotency_key: Option<String>,
}

/// Start, release or resume: a lifecycle step that carries nothing beside its Goal.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct GoalLifecycleArgs {
    #[schemars(description = GOAL_DOC)]
    pub goal: String,
    #[serde(default)]
    #[schemars(description = SPACE_DOC)]
    pub space: Option<String>,
    #[schemars(description = idempotency_key_doc())]
    pub idempotency_key: Option<String>,
}

/// The version an edit is made from, in `space` when it names one: `raw`
/// names that version, or the series (`Proxiima.Goals.editedVersion`).
async fn existing_goal(
    ctx: &ToolCtx,
    raw: &str,
    space: Option<&str>,
    repeats: Option<RepeatedGoalEdit<'_>>,
) -> Result<StoredGoal, ToolError> {
    let named = ctx.resolve_goal(raw)?;
    let selected = space
        .map(|raw| {
            super::memory_spaces::resolve_space_owner(
                ctx,
                Some(raw),
                super::memory_spaces::SpaceDefault::Current,
            )
        })
        .transpose()?;
    let series = GoalHandle::new(named.into_inner());
    let engine = ctx.engine();
    let version = engine
        .edited_goal_version(ctx.authz(), series, repeats)
        .await?
        .unwrap_or(named);
    // `Proxiima.Goals.editSpaceMatches`.
    goal_version(ctx, version, repeats.is_some())
        .await?
        .filter(|goal| selected.is_none_or(|space| space.owner == goal.owner))
        .ok_or_else(|| ToolError::NotFound(crate::engine::GOAL_NOT_FOUND.into()))
}

/// The Goal version `prior`. An edit with a key `may_repeat` one that was
/// admitted before the Goal was forgotten, so a forgotten Goal of an owner
/// whose Goals the caller works is found too: the stored request decides the
/// answer, and a new one finds nothing to edit.
async fn goal_version(
    ctx: &ToolCtx,
    prior: crate::GoalId,
    may_repeat: bool,
) -> Result<Option<StoredGoal>, ToolError> {
    let mut request = crate::verbs::query::QueryRequest::readable();
    request.entity_kind = Some(crate::EntityKind::Goal);
    request.goal_ids = vec![prior];
    request.supersession = crate::verbs::query::SupersessionStatus::IncludeSuperseded;
    request.include_payloads = false;
    request.limit = 1;
    let engine = ctx.engine();
    let read = engine.query(ctx.authz(), &request).await?.goals.pop();
    Ok(match read {
        Some(row) => Some(StoredGoal {
            owner: row.owner,
            series: GoalHandle::new(row.handle),
            version: prior,
            schema_id: row.schema_id,
            title: row.title,
            text: row.text,
        }),
        None if may_repeat => engine
            .worked_goal(ctx.authz(), prior)
            .await?
            .map(crate::engine::WorkedGoal::into_stored)
            .filter(|goal| goal.version == prior),
        None => None,
    })
}

/// The key an edit is stored under: the caller's, or a fresh one with `prefix`.
fn edit_request_id(prefix: &str, key: Option<IdempotencyKey>) -> Result<IdempotencyKey, ToolError> {
    key.map_or_else(|| IdempotencyKey::generated(prefix), Ok)
        .map_err(ToolError::InvalidInput)
}

fn edit_key(raw: Option<String>) -> Result<Option<IdempotencyKey>, ToolError> {
    raw.map(IdempotencyKey::new)
        .transpose()
        .map_err(ToolError::InvalidInput)
}

async fn goal_transition(
    ctx: ToolCtx,
    goal: &str,
    space: Option<&str>,
    transition: GoalTransitionKind,
    idempotency_key: Option<String>,
) -> Result<GoalWriteOutput, ToolError> {
    let key = edit_key(idempotency_key)?;
    let repeats = key.as_ref().map(RepeatedGoalEdit::Edit);
    let StoredGoal { owner, version, .. } = existing_goal(&ctx, goal, space, repeats).await?;
    let request_id = edit_request_id("goal_transition", key)?;
    let engine = ctx.engine();
    let outcome = engine
        .transition_goal(
            ctx.authz(),
            &GoalTransitionRequest {
                owner,
                prior_goal_id: version,
                transition,
                authorship: GoalAuthorship::User,
                request_id,
                author_self_perspective_id: ctx.caller_self_perspective(),
            },
        )
        .await
        .map_err(ToolError::from)?;
    Ok(format_goal_write_output(owner, &outcome))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GoalMarkAchievedArgs {
    #[schemars(description = GOAL_DOC)]
    pub goal: String,
    #[serde(default)]
    #[schemars(description = EVIDENCE_DOC)]
    pub evidence: Vec<String>,
    #[serde(default)]
    #[schemars(
        with = "Option<String>",
        length(min = 1, max = MAX_GOAL_NOTE_CHARS),
        description = reason_doc(MAX_GOAL_NOTE_CHARS)
    )]
    pub reason: Option<GoalNote>,
    #[serde(default)]
    #[schemars(description = SPACE_DOC)]
    pub space: Option<String>,
    #[schemars(description = idempotency_key_doc())]
    pub idempotency_key: Option<String>,
}

async fn goal_mark_achieved(
    ctx: ToolCtx,
    args: GoalMarkAchievedArgs,
) -> Result<GoalWriteOutput, ToolError> {
    let key = edit_key(args.idempotency_key)?;
    let repeats = key.as_ref().map(RepeatedGoalEdit::Edit);
    let StoredGoal { owner, version, .. } =
        existing_goal(&ctx, &args.goal, args.space.as_deref(), repeats).await?;
    let (evidence, names_another_store) = local_evidence(&ctx, &args.evidence)?;
    let request_id = edit_request_id("goal_mark_achieved", key)?;
    let mut request = GoalMarkAchievedRequest {
        owner,
        prior_goal_id: version,
        authorship: GoalAuthorship::System(SystemOrigin::Tool),
        request_id,
        evidence,
        note: args.reason,
        author_self_perspective_id: ctx.caller_self_perspective(),
    };
    let engine = ctx.engine();
    // `Proxiima.Goals.requestReplay`, as in `goal_set`.
    if names_another_store {
        if let Some(replay) = engine
            .goal_mark_achieved_replay(ctx.authz(), &request)
            .await
            .map_err(ToolError::from)?
        {
            return Ok(format_goal_write_output(owner, &replay));
        }
        request.evidence = resolve_goal_evidence_handles(&ctx, &args.evidence).await?;
    }
    let outcome = engine
        .mark_goal_achieved(ctx.authz(), &request)
        .await
        .map_err(ToolError::from)?;
    Ok(format_goal_write_output(owner, &outcome))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GoalModifyArgs {
    #[schemars(description = GOAL_DOC)]
    pub goal: String,
    #[serde(flatten)]
    pub payload: GoalPayloadChange,
    #[schemars(description = EVIDENCE_DOC)]
    pub evidence: Option<Vec<String>>,
    #[serde(default)]
    #[schemars(description = MOTIVATED_BY_DOC)]
    pub motivated_by: Option<Vec<String>>,
    #[serde(default)]
    #[schemars(description = PREREQUISITES_DOC)]
    pub prerequisites: Option<Vec<String>>,
    #[serde(default)]
    #[schemars(description = SPACE_DOC)]
    pub space: Option<String>,
    #[schemars(description = idempotency_key_doc())]
    pub idempotency_key: Option<String>,
}

async fn goal_modify(ctx: ToolCtx, args: GoalModifyArgs) -> Result<GoalWriteOutput, ToolError> {
    if args.payload.names_none()
        && args.evidence.is_none()
        && args.motivated_by.is_none()
        && args.prerequisites.is_none()
    {
        return Err(ToolError::InvalidInput(
            "modify names no field to change".into(),
        ));
    }
    let key = edit_key(args.idempotency_key)?;
    let repeats = key.as_ref().map(RepeatedGoalEdit::Edit);
    let version = existing_goal(&ctx, &args.goal, args.space.as_deref(), repeats).await?;
    let (owner, prior) = (version.owner, version.version);
    let payload = encode_goal_payload(&ctx, args.payload.onto(&ctx, version)?)?;
    let named = match args.evidence.as_ref() {
        Some(handles) => Some(
            handles
                .iter()
                .map(|handle| ctx.resolve_memory(handle))
                .collect::<Result<Vec<_>, _>>()?,
        ),
        None => None,
    };
    let motivated_by = match args.motivated_by.as_ref() {
        Some(handles) => Some(resolve_goal_motivations(&ctx, handles)?),
        None => None,
    };
    let prerequisites = match args.prerequisites.as_deref() {
        Some(goals) => Some(goal_prerequisites(&ctx, goals).await?),
        None => None,
    };
    let request_id = edit_request_id("goal_modify", key)?;
    let mut request = GoalModifyRequest {
        owner,
        prior_goal_id: prior,
        replacement: payload,
        authorship: OPERATOR_AUTHORSHIP,
        request_id,
        evidence: named
            .as_ref()
            .map(|ids| ids.iter().copied().map(GoalEvidenceRef::new).collect()),
        motivated_by,
        prerequisites,
        author_self_perspective_id: ctx.caller_self_perspective(),
    };
    let engine = ctx.engine();
    // Only a supplied list names evidence; an omitted one states nothing and
    // reads nothing (`Proxiima.Goals.evidenceStatement`). Evidence of another
    // store is read at its source only for a write that has not committed:
    // an exact retry answers its stored result first
    // (`Proxiima.Goals.requestReplay`).
    if let Some(handles) = args.evidence.as_ref()
        && named
            .iter()
            .flatten()
            .any(|id| crate::memory_store_number(id.into_inner()) != engine.store_number())
    {
        if let Some(replay) = engine
            .goal_modify_replay(ctx.authz(), &request)
            .await
            .map_err(ToolError::from)?
        {
            return Ok(format_goal_write_output(owner, &replay));
        }
        request.evidence = Some(resolve_goal_evidence_handles(&ctx, handles).await?);
    }
    let outcome = engine
        .modify_goal(ctx.authz(), &request)
        .await
        .map_err(ToolError::from)?;
    Ok(format_goal_write_output(owner, &outcome))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GoalDecomposeArgs {
    #[schemars(description = GOAL_DOC)]
    pub goal: String,
    #[schemars(
        length(min = 1, max = MAX_CHILD_GOALS),
        description = format!("1-{MAX_CHILD_GOALS} child Goals.")
    )]
    pub children: Vec<ChildGoalInput>,
    #[serde(default)]
    #[schemars(description = MOTIVATED_BY_DOC)]
    pub motivated_by: Vec<String>,
    #[serde(default)]
    #[schemars(description = SPACE_DOC)]
    pub space: Option<String>,
    #[serde(default)]
    #[schemars(description = idempotency_key_doc())]
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ChildGoalInput {
    #[serde(flatten)]
    pub payload: GoalPayloadArgs,
    #[serde(default)]
    #[schemars(description = "Fact or Abstraction UUIDs.")]
    pub evidence: Vec<String>,
    #[serde(default)]
    #[schemars(
        description = "Existing Goal UUIDs to be Achieved first. Exclude children in this request."
    )]
    pub prerequisites: Vec<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct GoalDecomposeOutput {
    pub parent_goal: String,
    pub children: Vec<GoalWriteOutput>,
    pub idempotent_replay: bool,
}

async fn goal_decompose(
    ctx: ToolCtx,
    args: GoalDecomposeArgs,
) -> Result<GoalDecomposeOutput, ToolError> {
    // Check the child-derived root bound first so an overlong key fails before resolution or child construction.
    let named = args.idempotency_key.is_some();
    let root_key = args
        .idempotency_key
        .map_or_else(
            || IdempotencyKey::generated(DECOMPOSE_CHILD_PREFIX),
            |key| {
                let hint = "(child keys append \":<index>\")";
                IdempotencyKey::new_bounded(key, DECOMPOSE_ROOT_KEY_MAX, hint)
            },
        )
        .map_err(ToolError::InvalidInput)?;
    ChildGoalDrafts::admit_count(args.children.len()).map_err(ToolError::InvalidInput)?;
    let child_key = |index| {
        // Cannot fail: the root bound leaves room for every child key.
        root_key
            .child(DECOMPOSE_CHILD_PREFIX, index)
            .map_err(|reason| ToolError::Other(format!("decompose child key invariant: {reason}")))
    };
    let first_child = child_key(0)?;
    let repeats = named.then_some(RepeatedGoalEdit::Decompose(&first_child));
    // The children join the parent's own owner, as every other edit of a Goal does.
    let StoredGoal {
        owner,
        version: parent,
        ..
    } = existing_goal(&ctx, &args.goal, args.space.as_deref(), repeats).await?;
    let motivated_by = resolve_goal_motivations(&ctx, &args.motivated_by)?;
    let topology =
        GoalTopologyWrite::new(motivated_by, Vec::new(), Vec::new()).map_err(ToolError::from)?;
    // The children often wait on the same Goals: one read names them all.
    let waited_on = args.children.iter().flat_map(|child| &child.prerequisites);
    let mut waited_on = ctx.resolve_each_goal_series(waited_on).await?.into_iter();
    let mut children = Vec::with_capacity(args.children.len());
    let mut names_another_store = false;
    for (index, child) in args.children.iter().enumerate() {
        let (evidence, remote) = local_evidence(&ctx, &child.evidence)?;
        names_another_store |= remote;
        children.push(ChildGoalDraft {
            payload: encode_goal_payload(&ctx, child.payload.clone())?,
            evidence,
            prerequisites: GoalPrerequisites::new(
                waited_on.by_ref().take(child.prerequisites.len()).collect(),
            )
            .map_err(ToolError::from)?,
            request_id: child_key(index)?,
        });
    }
    let mut request = GoalDecomposeRequest {
        owner,
        parent_goal_id: parent,
        authorship: OPERATOR_AUTHORSHIP,
        topology,
        children: ChildGoalDrafts::new(children).map_err(ToolError::InvalidInput)?,
        author_self_perspective_id: ctx.caller_self_perspective(),
    };
    let engine = ctx.engine();
    // `Proxiima.Goals.requestReplay`, as in `goal_set`.
    let replay = if names_another_store {
        engine
            .goal_decompose_replay(ctx.authz(), &request)
            .await
            .map_err(ToolError::from)?
    } else {
        None
    };
    let outcome = if let Some(replay) = replay {
        replay
    } else {
        if names_another_store {
            for (draft, child) in request.children.iter_mut().zip(&args.children) {
                draft.evidence = resolve_goal_evidence_handles(&ctx, &child.evidence).await?;
            }
        }
        engine
            .decompose_goal(ctx.authz(), &request)
            .await
            .map_err(ToolError::from)?
    };
    Ok(GoalDecomposeOutput {
        parent_goal: parent.into_inner().to_string(),
        children: outcome
            .children
            .into_iter()
            .map(|child| format_goal_write_output(owner, &child.outcome))
            .collect(),
        idempotent_replay: outcome.idempotent_replay,
    })
}

pub(crate) fn encode_goal_payload(
    ctx: &ToolCtx,
    args: GoalPayloadArgs,
) -> Result<GoalPayloadWrite, ToolError> {
    let title = validate_trimmed_len("goal title", &args.title, MAX_GOAL_TITLE_CHARS)?;
    let text = validate_trimmed_len("goal text", &args.text, MAX_GOAL_TEXT_CHARS)?;
    let schema_id = SchemaId::new(args.schema_id);
    let schema_version = goal_schema_version(ctx.registry(), &schema_id, args.schema_version)?;
    let schema = ctx
        .registry()
        .lookup_payload(&schema_id, schema_version, PayloadKind::Goal)
        .ok_or_else(|| {
            ToolError::InvalidInput(format!(
                "unregistered GoalPayload schema {} v{}",
                schema_id.as_str(),
                schema_version.into_inner(),
            ))
        })?;
    if !args.body.is_object() {
        return Err(ToolError::InvalidInput(format!(
            "body for GoalPayload schema {} v{} must be a JSON object",
            schema_id.as_str(),
            schema_version.into_inner(),
        )));
    }
    let protocol_payload = ctx
        .registry()
        .ingest_protocol_payload(&schema_id, schema_version, PayloadKind::Goal, &args.body)
        .map_err(ToolError::InvalidInput)?;
    let sidecar_payload = schema
        .sidecar_table
        .is_some()
        .then_some(protocol_payload.sidecar_payload);
    let payload_bytes = protocol_payload.key_bytes.ok_or_else(|| {
        ToolError::InvalidInput(format!(
            "GoalPayload schema {} v{} did not produce key bytes",
            schema_id.as_str(),
            schema_version.into_inner(),
        ))
    })?;
    Ok(GoalPayloadWrite {
        schema_id,
        schema_version,
        title: title.to_string(),
        text: text.to_string(),
        payload: payload_bytes,
        sidecar_payload,
    })
}

/// The named evidence as local refs, and whether any names another store: such
/// a write looks up its stored replay before it reads that evidence at its
/// source (`Proxiima.Goals.requestReplay`).
fn local_evidence(
    ctx: &ToolCtx,
    evidence: &[String],
) -> Result<(Vec<GoalEvidenceRef>, bool), ToolError> {
    let ids = evidence
        .iter()
        .map(|handle| ctx.resolve_memory(handle))
        .collect::<Result<Vec<_>, _>>()?;
    let store_number = ctx.engine().store_number();
    let remote = ids
        .iter()
        .any(|id| crate::memory_store_number(id.into_inner()) != store_number);
    Ok((ids.into_iter().map(GoalEvidenceRef::new).collect(), remote))
}

/// Resolve bare UUIDs, reading other-store evidence at its source as the caller;
/// it is refused when its store is unavailable or the caller may not read it.
pub(crate) async fn resolve_goal_evidence_handles(
    ctx: &ToolCtx,
    evidence: &[String],
) -> Result<Vec<GoalEvidenceRef>, ToolError> {
    let ids = evidence
        .iter()
        .map(|handle| ctx.resolve_memory(handle))
        .collect::<Result<Vec<_>, _>>()?;
    let store_number = ctx.engine().store_number();
    // The remote reads run together under one call-wide deadline, so a goal
    // naming several memories of other stores takes the slowest read.
    let remote_ids: Vec<uuid::Uuid> = ids
        .iter()
        .map(|id| id.into_inner())
        .filter(|id| crate::memory_store_number(*id) != store_number)
        .collect();
    let mut remote = super::other_stores::resolve_remote_origins(ctx, &remote_ids)
        .await?
        .into_iter();
    Ok(ids
        .into_iter()
        .map(|id| {
            if crate::memory_store_number(id.into_inner()) == store_number {
                GoalEvidenceRef::new(id)
            } else {
                GoalEvidenceRef::remote(remote.next().expect("one origin per remote evidence"))
            }
        })
        .collect())
}

fn resolve_goal_motivations(
    ctx: &ToolCtx,
    handles: &[String],
) -> Result<Vec<GoalMotivationRef>, ToolError> {
    handles
        .iter()
        .map(|raw| ctx.resolve_memory(raw).map(GoalMotivationRef::perspective))
        .collect::<Result<Vec<_>, _>>()
}

/// Model-facing Goal authorship records only the operator category. Writer
/// attribution is stored separately from authorship and replay identity.
pub(crate) const OPERATOR_AUTHORSHIP: GoalAuthorship =
    GoalAuthorship::System(SystemOrigin::Operator);

fn format_goal_write_output(owner: crate::OwnerId, outcome: &GoalWriteOutcome) -> GoalWriteOutput {
    GoalWriteOutput {
        handle: outcome.goal_id.into_inner().to_string(),
        goal_handle: outcome.goal_handle.into_inner().to_string(),
        owner: owner.into_inner(),
        edge_count: outcome.edge_count,
        idempotent_replay: outcome.idempotent_replay,
        forgotten: outcome.forgotten,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AuthPath, AuthzContext, MemoryId, OwnerId, SpiiceRegistry, UserId};
    use std::sync::Arc;

    fn test_ctx() -> ToolCtx {
        let owner = OwnerId::from(UserId::new(uuid::Uuid::now_v7()));
        crate::test_fixtures::tool_ctx_with(
            owner,
            AuthzContext::single_owner(&owner, AuthPath::HostBearer),
            Arc::new(SpiiceRegistry::new().freeze_or_panic_for_tests()),
            crate::SpiiceServices::default(),
            crate::ToolCaller::new("m", "c", "0"),
        )
    }

    #[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
    struct Versioned<const VERSION: u32>;

    impl<const VERSION: u32> crate::GoalPayload for Versioned<VERSION> {
        const SCHEMA_ID: &'static str = "test/versioned-goal";
        const SCHEMA_VERSION: u32 = VERSION;

        fn goal_key(&self) -> Vec<u8> {
            crate::PayloadKeyBuilder::new(Self::SCHEMA_ID, Self::SCHEMA_VERSION).finish()
        }
    }

    impl<const VERSION: u32> crate::PayloadProjection for Versioned<VERSION> {
        const KEY_FIELDS: &'static [crate::KeyField<Self>] = &[];
        fn display(&self) -> crate::PayloadDisplay {
            crate::PayloadDisplay::default()
        }
        fn durable(&self) -> Result<crate::DurablePayload, String> {
            Ok(crate::DurablePayloadBuilder::new().finish())
        }
    }

    #[test]
    fn a_schema_version_left_out_is_the_only_one_registered() {
        let mut registry = SpiiceRegistry::new();
        registry.add_goal_schema_or_panic_for_tests::<Versioned<2>>();
        let one = registry.freeze_or_panic_for_tests();
        let mut registry = SpiiceRegistry::new();
        registry.add_goal_schema_or_panic_for_tests::<Versioned<2>>();
        registry.add_goal_schema_or_panic_for_tests::<Versioned<3>>();
        let two = registry.freeze_or_panic_for_tests();
        let id = <Versioned<2> as crate::GoalPayload>::schema_id();

        assert_eq!(
            goal_schema_version(&one, &id, None).unwrap(),
            SchemaVersion::new(2)
        );
        assert_eq!(
            goal_schema_version(&two, &id, Some(3)).unwrap(),
            SchemaVersion::new(3)
        );
        let several = goal_schema_version(&two, &id, None).expect_err("two are registered");
        assert!(
            several.to_string().contains("send `schema_version`"),
            "{several}"
        );
    }

    fn valid_goal_payload_args() -> GoalPayloadArgs {
        GoalPayloadArgs {
            schema_id: "core/simple-text-v1".into(),
            schema_version: None,
            title: "test goal".into(),
            text: "test goal body".into(),
            body: serde_json::json!({}),
        }
    }

    /// `children` valid children under a fresh parent, keyed by `root`;
    /// child 0 gets an unresolvable evidence handle when `bad_first`.
    fn decompose_args(
        root: String,
        children: usize,
        bad_first: bool,
        target: MemoryId,
    ) -> GoalDecomposeArgs {
        GoalDecomposeArgs {
            goal: uuid::Uuid::now_v7().to_string(),
            children: (0..children)
                .map(|index| ChildGoalInput {
                    payload: valid_goal_payload_args(),
                    evidence: vec![if bad_first && index == 0 {
                        format!("F:{}", uuid::Uuid::now_v7())
                    } else {
                        crate::new_memory_uuid(0).to_string()
                    }],
                    prerequisites: Vec::new(),
                })
                .collect(),
            motivated_by: vec![target.into_inner().to_string()],
            space: None,
            idempotency_key: Some(root),
        }
    }

    #[test]
    fn goal_actions_declare_the_ledger_command_effects() {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../../../tests/ledger_vectors.json")).unwrap();
        let rows = vectors["Proxiima.Goals.commandEffect"].as_array().unwrap();
        assert!(!rows.is_empty());
        for row in rows {
            let action = match &row["in"][0] {
                serde_json::Value::String(event) => match event.as_str() {
                    "achieve" => "mark_achieved",
                    other => other,
                },
                event => {
                    assert!(event.get("pause").is_some(), "{row}");
                    "pause"
                }
            };
            let spec = CoreGoalTool::ACTION_ARG_SPECS
                .iter()
                .find(|spec| spec.action == action)
                .unwrap_or_else(|| panic!("core_goal serves {action}"));
            assert_eq!(
                crate::authz::effect_vector(spec.effect),
                row["out"],
                "{action}"
            );
        }
    }

    /// #479 item 5: a root key one char over the documented bound is refused
    /// up front with a root-key error, before any child is built: not on a
    /// child's evidence, not on a child key at index 10, and not silently
    /// accepted when few children keep every child key short enough.
    // `Proxiima.Goals.decomposeRootKeyMax`.
    #[tokio::test]
    async fn decompose_root_key_one_over_bound_is_refused_before_children() {
        let ctx = test_ctx();
        let target = MemoryId::new(uuid::Uuid::now_v7());
        for (children, bad_first) in [
            (MAX_CHILD_GOALS, true),
            (MAX_CHILD_GOALS, false),
            (1, true),
            (1, false),
        ] {
            let err = goal_decompose(
                ctx.clone(),
                decompose_args(
                    "k".repeat(DECOMPOSE_ROOT_KEY_MAX + 1),
                    children,
                    bad_first,
                    target,
                ),
            )
            .await
            .expect_err("an over-long root key is refused");
            assert!(
                matches!(err, ToolError::InvalidInput(ref message)
                    if message.starts_with(&format!("idempotency_key must be at most {DECOMPOSE_ROOT_KEY_MAX} chars"))),
                "{children} children, bad first evidence {bad_first}: {err:?}"
            );
        }
    }

    // `Proxiima.Goals.decomposeRootKeyMax`.
    #[test]
    fn decompose_root_bound_is_advertised() {
        let schema = serde_json::to_value(schemars::schema_for!(GoalDecomposeArgs))
            .expect("schema serializes");
        let description = schema["properties"]["idempotency_key"]["description"]
            .as_str()
            .expect("the root key is described");
        assert!(
            description.contains(&format!("at most {DECOMPOSE_ROOT_KEY_MAX} chars")),
            "the advertised bound is the enforced one: {description}"
        );
    }

    #[tokio::test]
    async fn goal_evidence_rejects_prefixed_ids_before_storage() {
        let ctx = test_ctx();
        for prefix in ['F', 'A', 'P', 'G'] {
            let raw = format!("{prefix}:{}", uuid::Uuid::now_v7());
            let err = resolve_goal_evidence_handles(&ctx, &[raw])
                .await
                .expect_err("bare UUID required");
            assert!(matches!(err, ToolError::InvalidInput(_)), "{err}");
        }
    }

    // `Proxiima.Goals.pauseReasonMax` and `Proxiima.Goals.displayAdmitted`.
    #[test]
    fn pause_reason_bound_is_advertised_and_enforced_on_deserialization() {
        let schema =
            serde_json::to_value(schemars::schema_for!(GoalPauseArgs)).expect("schema serializes");
        let reason_schema = &schema["properties"]["reason"];
        assert_eq!(reason_schema["type"], serde_json::json!("string"));
        assert_eq!(reason_schema["minLength"], serde_json::json!(1));
        assert_eq!(
            reason_schema["maxLength"],
            serde_json::json!(MAX_GOAL_PAUSE_REASON_CHARS)
        );
        let required = schema["required"].as_array().expect("required array");
        assert!(required.iter().any(|field| field == "reason"));

        let goal = uuid::Uuid::now_v7().to_string();
        let ok: CoreGoalArgs = serde_json::from_value(serde_json::json!({
            "action": "pause",
            "goal": goal,
            "pending": "keep",
            "reason": "  waiting on upstream approval  ",
        }))
        .expect("valid pause deserializes");
        let CoreGoalArgs::Pause(pause) = ok else {
            panic!("expected pause variant");
        };
        assert_eq!(pause.reason.as_str(), "waiting on upstream approval");

        for bad in [
            serde_json::json!({
                "action": "pause",
                "goal": goal,
                "pending": "keep",
            }),
            serde_json::json!({
                "action": "pause",
                "goal": goal,
                "pending": "keep",
                "reason": "   ",
            }),
            serde_json::json!({
                "action": "pause",
                "goal": goal,
                "pending": "keep",
                "reason": "x".repeat(MAX_GOAL_PAUSE_REASON_CHARS + 1),
            }),
        ] {
            assert!(
                serde_json::from_value::<CoreGoalArgs>(bad.clone()).is_err(),
                "must reject {bad}"
            );
        }
    }
}
