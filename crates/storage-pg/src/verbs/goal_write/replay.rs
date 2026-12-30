use super::{
    AchieveGoalAtomicRequest, ChildGoalDraft, CreateGoalAtomicRequest, DecomposeGoalAtomicRequest,
    DecomposeGoalOutcome, DecomposedGoalOutcome, GoalAuthorship, GoalDraft, GoalEditKey, GoalId,
    GoalPayloadWrite, GoalReplayOutcome, GoalReplayRequest, GoalRequestKey, GoalWriteOutcome,
    ModifyGoalAtomicRequest, OwnerId, PgConnection, Postgres, StorageError, SystemOrigin,
    Transaction, TransitionGoalAtomicRequest, internal, map_err,
};
use crate::lifecycle_scope::{LifecycleRead, PgLifecycleScope};
use crate::verbs::goal_timeseries::goal_request_join;
use proxiima_core::OwnerScope;
use proxiima_core::goal_collaboration::{GoalEditPermit, GoalHandle};
use proxiima_core::storage_ports::RepeatedGoalEdit;
use proxiima_core::verbs::goal_write::GoalTransitionKind;
use proxiima_core::verbs::idempotency::{IdempotencyKey, KeyVerdict, judge};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;

fn authorship_declaration(authorship: &GoalAuthorship) -> &'static str {
    match authorship {
        GoalAuthorship::User => "user",
        GoalAuthorship::System(SystemOrigin::Operator) => {
            proxiima_core::ledger!(Proxiima.Goals.operatorAuthorship)
        }
        GoalAuthorship::System(SystemOrigin::Tool) => "system_tool",
        GoalAuthorship::External => "external",
    }
}

#[derive(Debug, Serialize)]
struct ReplaySidecar {
    kind: ReplayPayloadKind,
    schema_id: String,
    schema_version: u32,
    payload: proxiima_core::DurablePayload,
}

#[derive(Debug, Serialize)]
struct ReplayPayload {
    schema_id: String,
    schema_version: u32,
    title: String,
    text: String,
    payload: Vec<u8>,
    sidecar: Option<ReplaySidecar>,
}

#[derive(Debug, Serialize)]
struct CreateBody {
    draft: ReplayDraft,
}

#[derive(Debug, Serialize)]
struct ReplayDraft {
    schema_id: String,
    schema_version: u32,
    title: String,
    text: String,
    payload: Vec<u8>,
    sidecar: Option<ReplaySidecar>,
    state: ReplayGoalState,
    topology: ReplayTopology,
    supersedes_goal_id: Option<uuid::Uuid>,
    authorship: &'static str,
}

#[derive(Debug, Serialize)]
struct TransitionBody {
    prior_goal_id: uuid::Uuid,
    transition: ReplayTransitionKind,
    next_state: ReplayGoalState,
    authorship: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pending: Option<ReplayPendingWork>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<proxiima_core::PauseReason>,
    /// An abandon's note, absent when none, so a declaration an earlier
    /// release stored compares as before.
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<proxiima_core::GoalNote>,
}

#[derive(Debug)]
struct ReplayTransitionKind(GoalTransitionKind);

impl Serialize for ReplayTransitionKind {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(match &self.0 {
            GoalTransitionKind::Start => "start",
            GoalTransitionKind::Release => "release",
            GoalTransitionKind::Pause { .. } => "pause",
            GoalTransitionKind::Resume => "resume",
            GoalTransitionKind::Abandon { .. } => "abandon",
        })
    }
}

#[derive(Debug, Serialize)]
struct PriorAuthorshipBody {
    prior_goal_id: uuid::Uuid,
    authorship: &'static str,
    evidence: Option<Vec<ReplayEvidenceRef>>,
    /// Absent when none, as [`TransitionBody::note`].
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<proxiima_core::GoalNote>,
}

#[derive(Debug, Serialize)]
struct ModifyBody {
    prior_goal_id: uuid::Uuid,
    replacement: ReplayPayload,
    authorship: &'static str,
    evidence: Option<Vec<ReplayEvidenceRef>>,
    motivated_by: Option<Vec<ReplayMotivationRef>>,
    /// Absent when omitted, so a modify an earlier release declared, which
    /// could name none, compares as before.
    #[serde(skip_serializing_if = "Option::is_none")]
    prerequisites: Option<Vec<uuid::Uuid>>,
}

#[derive(Debug, Serialize)]
struct DecomposeChildBody {
    parent_goal_id: uuid::Uuid,
    authorship: &'static str,
    topology: ReplayTopology,
    child_index: usize,
    batch: Vec<String>,
    payload: ReplayPayload,
    evidence: Vec<ReplayEvidenceRef>,
    /// Absent when empty, as in [`ReplayTopology`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    prerequisites: Vec<uuid::Uuid>,
}

#[derive(Debug, Serialize)]
struct ReplayPayloadKind(&'static str);

impl From<proxiima_core::verbs::schema::PayloadKind> for ReplayPayloadKind {
    fn from(kind: proxiima_core::verbs::schema::PayloadKind) -> Self {
        use proxiima_core::verbs::schema::PayloadKind;
        Self(match kind {
            PayloadKind::Fact => "Fact",
            PayloadKind::Abstraction => "Abstraction",
            PayloadKind::Perspective => "Perspective",
            PayloadKind::Goal => "Goal",
            PayloadKind::CitedObject => "CitedObject",
        })
    }
}

#[derive(Debug)]
struct ReplayGoalState(proxiima_core::verbs::goal_write::GoalState);

impl Serialize for ReplayGoalState {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        use proxiima_core::verbs::goal_write::GoalState;
        serializer.serialize_str(match self.0 {
            GoalState::Active => "Active",
            GoalState::InProgress => "InProgress",
            GoalState::Paused => "Paused",
            GoalState::Achieved => "Achieved",
            GoalState::Abandoned => "Abandoned",
        })
    }
}

#[derive(Debug)]
struct ReplayPendingWork(proxiima_core::PendingWork);

impl Serialize for ReplayPendingWork {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(match self.0 {
            proxiima_core::PendingWork::Keep => "keep",
            proxiima_core::PendingWork::Discard => "discard",
        })
    }
}

#[derive(Debug, Serialize)]
struct ReplayMotivationRef {
    perspective_id: uuid::Uuid,
}

#[derive(Debug, Serialize)]
struct ReplayDependencyRef {
    goal_id: uuid::Uuid,
}

#[derive(Debug, Serialize)]
struct ReplayEvidenceRef {
    memory_id: uuid::Uuid,
}

#[derive(Debug, Serialize)]
struct ReplayTopology {
    motivated_by: Vec<ReplayMotivationRef>,
    dependencies: Vec<ReplayDependencyRef>,
    evidence: Vec<ReplayEvidenceRef>,
    /// Absent when empty: a declaration an earlier release stored names none
    /// and still compares exactly, so this field takes no version.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    prerequisites: Vec<uuid::Uuid>,
    /// The series a set follows up, absent when none, likewise.
    #[serde(skip_serializing_if = "Option::is_none")]
    follows: Option<uuid::Uuid>,
}

impl From<&proxiima_core::GoalTopologyWrite> for ReplayTopology {
    fn from(topology: &proxiima_core::GoalTopologyWrite) -> Self {
        Self {
            motivated_by: topology
                .motivated_by()
                .iter()
                .map(|reference| ReplayMotivationRef {
                    perspective_id: reference.perspective_id().into_inner(),
                })
                .collect(),
            dependencies: topology
                .dependencies()
                .iter()
                .map(|reference| ReplayDependencyRef {
                    goal_id: reference.goal_id().into_inner(),
                })
                .collect(),
            evidence: topology
                .evidence()
                .iter()
                .map(|reference| ReplayEvidenceRef {
                    memory_id: reference.memory_id().into_inner(),
                })
                .collect(),
            prerequisites: prerequisite_declaration(topology.prerequisites()),
            follows: topology.follows().map(GoalHandle::into_inner),
        }
    }
}

fn prerequisite_declaration(prerequisites: &proxiima_core::GoalPrerequisites) -> Vec<uuid::Uuid> {
    prerequisites
        .handles()
        .iter()
        .map(|handle| handle.into_inner())
        .collect()
}

impl From<proxiima_core::GoalEvidenceRef> for ReplayEvidenceRef {
    fn from(reference: proxiima_core::GoalEvidenceRef) -> Self {
        Self {
            memory_id: reference.memory_id().into_inner(),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "verb")]
enum ReplayCommand {
    #[serde(rename = "create")]
    Create(CreateBody),
    #[serde(rename = "transition")]
    Transition(TransitionBody),
    #[serde(rename = "achieve")]
    Achieve(PriorAuthorshipBody),
    #[serde(rename = "modify")]
    Modify(ModifyBody),
    #[serde(rename = "decompose_child")]
    DecomposeChild(DecomposeChildBody),
}

/// The verb a stored declaration names, read before its body so a
/// declaration an earlier release stored is recognised by its verb's version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
enum ReplayVerb {
    #[serde(rename = "create")]
    Create,
    #[serde(rename = "transition")]
    Transition,
    #[serde(rename = "achieve")]
    Achieve,
    #[serde(rename = "modify")]
    Modify,
    #[serde(rename = "decompose_child")]
    DecomposeChild,
}

impl ReplayVerb {
    /// The shape a verb's declaration is stored in. A change to what a verb
    /// declares takes its next version, so the retry of a declaration an
    /// earlier release stored answers
    /// [`StorageError::ReplayStoredByEarlierRelease`] instead of a false
    /// conflict or a false replay. Revisions name their motivations and
    /// decomposition children their whole request since version 2; transitions
    /// name their transition kind since version 2 and pause `reason` since
    /// version 3. A field that is left out when it declares nothing, as
    /// `prerequisites` is, takes no version: every earlier declaration
    /// declared nothing there and compares exactly.
    const fn version(self) -> u8 {
        match self {
            Self::Create | Self::Achieve => 1,
            Self::Modify | Self::DecomposeChild => 2,
            Self::Transition => 3,
        }
    }
}

impl ReplayCommand {
    const fn verb(&self) -> ReplayVerb {
        match self {
            Self::Create(_) => ReplayVerb::Create,
            Self::Transition(_) => ReplayVerb::Transition,
            Self::Achieve(_) => ReplayVerb::Achieve,
            Self::Modify(_) => ReplayVerb::Modify,
            Self::DecomposeChild(_) => ReplayVerb::DecomposeChild,
        }
    }
}

#[derive(Debug, Deserialize)]
struct StoredDeclarationHead {
    version: u8,
    verb: ReplayVerb,
}

/// A Goal command declaration in its verb's current version
/// ([`ReplayVerb::version`]). The closed command enum owns the verb
/// spelling, so a declaration cannot pair one verb with another verb's body.
#[derive(Debug, Serialize)]
pub(super) struct ReplayDeclaration {
    version: u8,
    #[serde(flatten)]
    command: ReplayCommand,
}

#[derive(Debug, Deserialize, Serialize)]
struct StoredReplayDeclaration {
    version: u8,
    #[serde(flatten)]
    command: StoredReplayCommand,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "verb", deny_unknown_fields)]
enum StoredReplayCommand {
    #[serde(rename = "create")]
    Create(StoredCreateBody),
    #[serde(rename = "transition")]
    Transition(StoredTransitionBody),
    #[serde(rename = "achieve")]
    Achieve(StoredPriorAuthorshipBody),
    #[serde(rename = "modify")]
    Modify(StoredModifyBody),
    #[serde(rename = "decompose_child")]
    DecomposeChild(StoredDecomposeChildBody),
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredCreateBody {
    draft: StoredDraft,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredDraft {
    schema_id: String,
    schema_version: u32,
    title: String,
    text: String,
    payload: Vec<u8>,
    sidecar: Option<StoredSidecar>,
    state: StoredGoalState,
    topology: StoredTopology,
    supersedes_goal_id: Option<uuid::Uuid>,
    authorship: StoredAuthorship,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredPayload {
    schema_id: String,
    schema_version: u32,
    title: String,
    text: String,
    payload: Vec<u8>,
    sidecar: Option<StoredSidecar>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredSidecar {
    kind: StoredPayloadKind,
    schema_id: String,
    schema_version: u32,
    payload: Value,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
enum StoredPayloadKind {
    Fact,
    Abstraction,
    Perspective,
    Goal,
    CitedObject,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
enum StoredGoalState {
    Active,
    InProgress,
    Paused,
    Achieved,
    Abandoned,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum StoredTransitionKind {
    Start,
    Release,
    Pause,
    Resume,
    Abandon,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum StoredAuthorship {
    User,
    SystemOperator,
    SystemTool,
    External,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum StoredPendingWork {
    Keep,
    Discard,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredTransitionBody {
    prior_goal_id: uuid::Uuid,
    transition: StoredTransitionKind,
    next_state: StoredGoalState,
    authorship: StoredAuthorship,
    #[serde(skip_serializing_if = "Option::is_none")]
    pending: Option<StoredPendingWork>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<proxiima_core::PauseReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    note: Option<proxiima_core::GoalNote>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredPriorAuthorshipBody {
    prior_goal_id: uuid::Uuid,
    authorship: StoredAuthorship,
    evidence: Option<Vec<StoredEvidenceRef>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    note: Option<proxiima_core::GoalNote>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredModifyBody {
    prior_goal_id: uuid::Uuid,
    replacement: StoredPayload,
    authorship: StoredAuthorship,
    evidence: Option<Vec<StoredEvidenceRef>>,
    motivated_by: Option<Vec<StoredMotivationRef>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prerequisites: Option<Vec<uuid::Uuid>>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredDecomposeChildBody {
    parent_goal_id: uuid::Uuid,
    authorship: StoredAuthorship,
    topology: StoredTopology,
    child_index: usize,
    batch: Vec<String>,
    payload: StoredPayload,
    evidence: Vec<StoredEvidenceRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    prerequisites: Vec<uuid::Uuid>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredTopology {
    motivated_by: Vec<StoredMotivationRef>,
    dependencies: Vec<StoredDependencyRef>,
    evidence: Vec<StoredEvidenceRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    prerequisites: Vec<uuid::Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    follows: Option<uuid::Uuid>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredMotivationRef {
    perspective_id: uuid::Uuid,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredDependencyRef {
    goal_id: uuid::Uuid,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredEvidenceRef {
    memory_id: uuid::Uuid,
}

fn rewrite_stored_topology(
    topology: &mut StoredTopology,
    map_memory: &dyn Fn(uuid::Uuid) -> Result<uuid::Uuid, StorageError>,
    map_goal: &dyn Fn(uuid::Uuid) -> Result<uuid::Uuid, StorageError>,
    map_series: &dyn Fn(uuid::Uuid) -> Result<uuid::Uuid, StorageError>,
) -> Result<(), StorageError> {
    rewrite_stored_prerequisites(&mut topology.prerequisites, map_series)?;
    // The followed series is carried as the stored row's
    // `follows_handle` is (`Proxiima.Goals.followRevision`), so a retry
    // after the evolution compares against the same series.
    topology.follows = topology.follows.map(map_series).transpose()?;
    for reference in &mut topology.motivated_by {
        reference.perspective_id = map_memory(reference.perspective_id)?;
    }
    for reference in &mut topology.dependencies {
        reference.goal_id = map_goal(reference.goal_id)?;
    }
    for reference in &mut topology.evidence {
        reference.memory_id = map_memory(reference.memory_id)?;
    }
    Ok(())
}

/// A declared prerequisite names a Goal series, so it follows the series the
/// evolution moves it to (`Proxiima.Goals.prerequisiteRevision`).
/// The list as the rewritten row stores it (`super::prerequisites::carry`).
fn rewrite_stored_prerequisites(
    prerequisites: &mut Vec<uuid::Uuid>,
    map_series: &dyn Fn(uuid::Uuid) -> Result<uuid::Uuid, StorageError>,
) -> Result<(), StorageError> {
    *prerequisites = super::prerequisites::carry(prerequisites, map_series)?;
    Ok(())
}

fn rewrite_stored_evidence(
    evidence: &mut [StoredEvidenceRef],
    map_memory: &dyn Fn(uuid::Uuid) -> Result<uuid::Uuid, StorageError>,
) -> Result<(), StorageError> {
    for reference in evidence {
        reference.memory_id = map_memory(reference.memory_id)?;
    }
    Ok(())
}

fn replacement_payload_value(
    replacement: &GoalPayloadWrite,
) -> Result<StoredPayload, StorageError> {
    let value = serde_json::to_value(payload_declaration(replacement)?)
        .map_err(|error| internal(format!("serialize replacement Goal payload: {error}")))?;
    serde_json::from_value(value)
        .map_err(|error| internal(format!("encode replacement Goal payload: {error}")))
}

/// Rewrite one persisted declaration at the database boundary. The stored
/// sidecar remains opaque JSON; only typed replay structure and IDs are parsed.
/// `replacement` is the payload of the declaration's result when that result
/// moves, and `None` when only a version or memory it names moves;
/// `map_series` takes a prerequisite to the series its Goal is in after the
/// evolution.
/// An earlier release's declaration answers only its refusal
/// ([`StorageError::ReplayStoredByEarlierRelease`]), so it stays as stored.
pub(crate) fn rewrite_goal_replay(
    raw: Value,
    replacement: Option<&GoalPayloadWrite>,
    map_memory: &dyn Fn(uuid::Uuid) -> Result<uuid::Uuid, StorageError>,
    map_goal: &dyn Fn(uuid::Uuid) -> Result<uuid::Uuid, StorageError>,
    map_series: &dyn Fn(uuid::Uuid) -> Result<uuid::Uuid, StorageError>,
) -> Result<Value, StorageError> {
    let head: StoredDeclarationHead = serde_json::from_value(raw.clone())
        .map_err(|error| internal(format!("invalid Goal replay declaration: {error}")))?;
    match head.version.cmp(&head.verb.version()) {
        std::cmp::Ordering::Less => return Ok(raw),
        std::cmp::Ordering::Equal => {}
        std::cmp::Ordering::Greater => {
            return Err(internal(format!(
                "unsupported Goal replay declaration version {}",
                head.version
            )));
        }
    }
    let mut declaration: StoredReplayDeclaration = serde_json::from_value(raw)
        .map_err(|error| internal(format!("invalid Goal replay declaration: {error}")))?;
    let replacement = replacement.map(replacement_payload_value).transpose()?;
    match &mut declaration.command {
        StoredReplayCommand::Create(body) => {
            if let Some(replacement) = &replacement {
                body.draft.payload.clone_from(&replacement.payload);
                body.draft.schema_id.clone_from(&replacement.schema_id);
                body.draft.schema_version = replacement.schema_version;
                body.draft.title.clone_from(&replacement.title);
                body.draft.text.clone_from(&replacement.text);
                body.draft.sidecar.clone_from(&replacement.sidecar);
            }
            body.draft.supersedes_goal_id =
                body.draft.supersedes_goal_id.map(map_goal).transpose()?;
            rewrite_stored_topology(&mut body.draft.topology, map_memory, map_goal, map_series)?;
        }
        StoredReplayCommand::Transition(body) => {
            body.prior_goal_id = map_goal(body.prior_goal_id)?;
        }
        StoredReplayCommand::Achieve(body) => {
            body.prior_goal_id = map_goal(body.prior_goal_id)?;
            if let Some(evidence) = &mut body.evidence {
                rewrite_stored_evidence(evidence, map_memory)?;
            }
        }
        StoredReplayCommand::Modify(body) => {
            body.prior_goal_id = map_goal(body.prior_goal_id)?;
            if let Some(replacement) = &replacement {
                body.replacement.clone_from(replacement);
            }
            if let Some(evidence) = &mut body.evidence {
                rewrite_stored_evidence(evidence, map_memory)?;
            }
            for reference in body.motivated_by.iter_mut().flatten() {
                reference.perspective_id = map_memory(reference.perspective_id)?;
            }
            if let Some(prerequisites) = &mut body.prerequisites {
                rewrite_stored_prerequisites(prerequisites, map_series)?;
            }
        }
        StoredReplayCommand::DecomposeChild(body) => {
            body.parent_goal_id = map_goal(body.parent_goal_id)?;
            if let Some(replacement) = &replacement {
                body.payload.clone_from(replacement);
            }
            rewrite_stored_topology(&mut body.topology, map_memory, map_goal, map_series)?;
            rewrite_stored_evidence(&mut body.evidence, map_memory)?;
            rewrite_stored_prerequisites(&mut body.prerequisites, map_series)?;
        }
    }
    serde_json::to_value(declaration).map_err(|error| {
        internal(format!(
            "serialize rewritten Goal replay declaration: {error}"
        ))
    })
}

fn replay_declaration(command: ReplayCommand) -> ReplayDeclaration {
    ReplayDeclaration {
        version: command.verb().version(),
        command,
    }
}

fn sidecar_declaration(
    sidecar: Option<&proxiima_core::SidecarPayload>,
) -> Result<Option<ReplaySidecar>, StorageError> {
    let Some(sidecar) = sidecar else {
        return Ok(None);
    };
    let payload = sidecar.durable().map_err(internal)?;
    Ok(Some(ReplaySidecar {
        kind: sidecar.kind.into(),
        schema_id: sidecar.schema_id.as_str().to_owned(),
        schema_version: sidecar.schema_version.into_inner(),
        payload,
    }))
}

fn payload_declaration(payload: &GoalPayloadWrite) -> Result<ReplayPayload, StorageError> {
    Ok(ReplayPayload {
        schema_id: payload.schema_id.as_str().to_owned(),
        schema_version: payload.schema_version.into_inner(),
        title: payload.title.clone(),
        text: payload.text.clone(),
        payload: payload.payload.clone(),
        sidecar: sidecar_declaration(payload.sidecar_payload.as_ref())?,
    })
}

fn draft_declaration(draft: &GoalDraft) -> Result<ReplayDraft, StorageError> {
    Ok(ReplayDraft {
        schema_id: draft.schema_id.as_str().to_owned(),
        schema_version: draft.schema_version.into_inner(),
        title: draft.title.clone(),
        text: draft.text.clone(),
        payload: draft.payload.clone(),
        sidecar: sidecar_declaration(draft.sidecar_payload.as_ref())?,
        state: ReplayGoalState(draft.state),
        topology: (&draft.topology).into(),
        supersedes_goal_id: draft.supersedes_goal_id.map(GoalId::into_inner),
        authorship: authorship_declaration(&draft.authorship),
    })
}

pub(super) fn create_replay_declaration(
    req: &CreateGoalAtomicRequest<'_>,
) -> Result<ReplayDeclaration, StorageError> {
    // `Proxiima.Goals.replayIdentity`. Session Self and write-act binding stay outside the body.
    Ok(replay_declaration(ReplayCommand::Create(CreateBody {
        draft: draft_declaration(&req.draft)?,
    })))
}

pub(super) fn transition_replay_declaration(
    req: &TransitionGoalAtomicRequest<'_>,
) -> ReplayDeclaration {
    let prior = req.prior_goal_id.into_inner();
    let (pending, reason, note) = match &req.transition {
        GoalTransitionKind::Pause { pending, reason } => {
            (Some(*pending), Some(reason.clone()), None)
        }
        GoalTransitionKind::Abandon { note } => (None, None, note.clone()),
        GoalTransitionKind::Start | GoalTransitionKind::Release | GoalTransitionKind::Resume => {
            (None, None, None)
        }
    };
    // `Proxiima.Goals.replayIdentity`. Only pause declares `pending` and `reason`;
    // `transition` distinguishes transitions that share a destination state (such as `resume` and
    // `release`).
    replay_declaration(ReplayCommand::Transition(TransitionBody {
        prior_goal_id: prior,
        transition: ReplayTransitionKind(req.transition.clone()),
        next_state: ReplayGoalState(req.transition.next_state()),
        authorship: authorship_declaration(&req.authorship),
        pending: pending.map(ReplayPendingWork),
        reason,
        note,
    }))
}

pub(super) fn achieve_replay_declaration(req: &AchieveGoalAtomicRequest<'_>) -> ReplayDeclaration {
    let prior = req.prior_goal_id.into_inner();
    replay_declaration(ReplayCommand::Achieve(PriorAuthorshipBody {
        prior_goal_id: prior,
        authorship: authorship_declaration(&req.authorship),
        evidence: Some(req.evidence.iter().copied().map(Into::into).collect()),
        note: req.note.clone(),
    }))
}

pub(super) fn modify_replay_declaration(
    req: &ModifyGoalAtomicRequest<'_>,
) -> Result<ReplayDeclaration, StorageError> {
    let prior = req.prior_goal_id.into_inner();
    Ok(replay_declaration(ReplayCommand::Modify(ModifyBody {
        prior_goal_id: prior,
        replacement: payload_declaration(&req.replacement)?,
        authorship: authorship_declaration(&req.authorship),
        evidence: req
            .evidence
            .as_ref()
            .map(|evidence| evidence.iter().copied().map(Into::into).collect()),
        motivated_by: req.motivated_by.as_ref().map(|motivations| {
            motivations
                .iter()
                .map(|reference| ReplayMotivationRef {
                    perspective_id: reference.perspective_id().into_inner(),
                })
                .collect()
        }),
        prerequisites: req.prerequisites.as_ref().map(prerequisite_declaration),
    })))
}

type ReplayProbeRow = (
    i64,
    Option<uuid::Uuid>,
    Option<uuid::Uuid>,
    bool,
    Option<i32>,
    Option<bool>,
    Option<sqlx::types::Json<StoredDeclarationHead>>,
);

/// Refuses a key whose declaration an earlier release stored for the same
/// verb in an older shape: it cannot be compared with this release's, so
/// neither a replay nor a conflict would be true. Another verb under the key
/// is a different request, and the comparison answers it as a conflict.
fn refuse_earlier_release(
    declaration: &ReplayDeclaration,
    stored: Option<&StoredDeclarationHead>,
    request_id: &IdempotencyKey,
) -> Result<(), StorageError> {
    match stored {
        Some(head)
            if head.verb == declaration.command.verb() && head.version < declaration.version =>
        {
            Err(StorageError::ReplayStoredByEarlierRelease {
                request_id: request_id.as_str().to_owned(),
            })
        }
        _ => Ok(()),
    }
}

fn decompose_child_replay_declaration(
    req: &DecomposeGoalAtomicRequest<'_>,
    child: &ChildGoalDraft,
    child_index: usize,
    batch: &[String],
) -> Result<ReplayDeclaration, StorageError> {
    let parent = req.parent_goal_id.into_inner();
    Ok(replay_declaration(ReplayCommand::DecomposeChild(
        DecomposeChildBody {
            parent_goal_id: parent,
            authorship: authorship_declaration(&req.authorship),
            topology: (&req.topology).into(),
            child_index,
            batch: batch.to_vec(),
            payload: payload_declaration(&child.payload)?,
            evidence: child.evidence.iter().copied().map(Into::into).collect(),
            prerequisites: prerequisite_declaration(&child.prerequisites),
        },
    )))
}

/// Every child declares the ordered keys of its whole request set, so
/// children of different requests never replay together; each child's own row
/// comparison covers its payload and evidence (`Proxiima.Goals.decomposeReplay`).
///
/// The shared topology is every child's, so it is refused here, before the
/// replay lookup and the write that both start from these declarations, when
/// it names what only a child or a set declares: a prerequisite, which each
/// child declares on its own (`Proxiima.Goals.prerequisiteRevision`), or a
/// follow-up, which a decomposed child never has
/// (`Proxiima.Goals.followRevision`).
fn decompose_replay_declarations(
    req: &DecomposeGoalAtomicRequest<'_>,
) -> Result<Vec<ReplayDeclaration>, StorageError> {
    if !req.topology.prerequisites().is_empty() {
        return Err(StorageError::ConstraintViolation(
            proxiima_core::verbs::goal_write::DECOMPOSE_PREREQUISITES_PER_CHILD.into(),
        ));
    }
    if req.topology.follows().is_some() {
        return Err(StorageError::ConstraintViolation(
            "follows applies to a set, not to a decomposition's children".into(),
        ));
    }
    let batch = req
        .children
        .iter()
        .map(|child| child.request_id.as_str().to_owned())
        .collect::<Vec<_>>();
    req.children
        .iter()
        .enumerate()
        .map(|(index, child)| decompose_child_replay_declaration(req, child, index, &batch))
        .collect()
}

async fn resolve_decompose_replay_set(
    conn: &mut PgConnection,
    req: &DecomposeGoalAtomicRequest<'_>,
    declarations: &[ReplayDeclaration],
) -> Result<Option<DecomposeGoalOutcome>, StorageError> {
    let request_ids = req
        .children
        .iter()
        .map(|child| child.request_id.as_str().to_owned())
        .collect::<Vec<_>>();
    let declaration_json = declarations
        .iter()
        .map(serde_json::to_string)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| internal(format!("serialize Goal replay declaration: {error}")))?;
    let rows: Vec<ReplayProbeRow> = sqlx::query_as(
        "SELECT r.ordinality::bigint, g.t, g.handle, g.forgotten_at IS NOT NULL, d.edge_count,
                d.declaration = r.declaration::jsonb,
                CASE WHEN d.declaration IS NOT NULL THEN
                  jsonb_build_object('version', d.declaration->'version', 'verb', d.declaration->'verb')
                END
           FROM unnest($2::text[], $3::text[]) WITH ORDINALITY
                  AS r(request_id, declaration, ordinality)
           LEFT JOIN proxiima_core.goal_replay_declaration d
             ON d.owner_id = $1 AND NOT d.edit_request AND d.request_id = r.request_id
           LEFT JOIN proxiima_core.goal admitted
             ON admitted.owner_id = $1 AND NOT admitted.edit_request
            AND admitted.request_id = r.request_id
           LEFT JOIN proxiima_core.goal g
             ON g.t = COALESCE(d.goal_t, admitted.t)
          ORDER BY r.ordinality",
    )
    .bind(req.owner.into_inner())
    .bind(&request_ids)
    .bind(&declaration_json)
    .fetch_all(&mut *conn)
    .await
    .map_err(map_err)?;
    if rows.len() != req.children.len() {
        return Err(internal(
            "Goal decomposition replay probe returned the wrong row count",
        ));
    }
    let mut replayed = Vec::with_capacity(rows.len());
    let mut reused: Option<&str> = None;
    for ((child, declaration), (_, goal_t, goal_handle, forgotten, edge_count, matches, stored)) in
        req.children.iter().zip(declarations).zip(rows)
    {
        let Some(goal_t) = goal_t else {
            replayed.push(None);
            continue;
        };
        let key = &child.request_id;
        refuse_earlier_release(declaration, stored.as_deref(), key)?;
        match judge(Some((goal_t, matches == Some(true))), key) {
            Ok(KeyVerdict::Replay(t)) => {
                reused.get_or_insert(child.request_id.as_str());
                let goal_handle =
                    goal_handle.ok_or_else(|| internal("Goal replay row missing stable handle"))?;
                let place = (t, goal_handle, forgotten);
                replayed.push(Some(replay_outcome(place, edge_count)?));
            }
            Ok(KeyVerdict::Fresh) => replayed.push(None),
            Err(conflict) => {
                return Err(idempotency_conflict(&conflict.key, Some(conflict.existing)));
            }
        }
    }
    // Nothing was reused, so the whole set is fresh.
    let Some(reused) = reused else {
        return Ok(None);
    };
    // `Proxiima.Goals.decomposeReplay`.
    let mut children = Vec::with_capacity(replayed.len());
    for outcome in replayed {
        let Some(outcome) = outcome else {
            return Err(idempotency_conflict(reused, None));
        };
        children.push(DecomposedGoalOutcome { outcome });
    }
    Ok(Some(DecomposeGoalOutcome {
        children,
        idempotent_replay: true,
    }))
}

/// The stored key of a Goal edit: the caller's key scoped to the Goal it
/// edits, whichever authority admits the caller. Authority is checked, not
/// keyed, so an exact retry finds its replay after the caller's route changes
/// (`Proxiima.Goals.requestReplay`). A Goal grant names the Goal it admits;
/// the owner's authority takes it from `series`, the edited version's own.
pub(super) fn edit_request_key(
    permit: &GoalEditPermit<'_>,
    prior: GoalId,
    series: Option<uuid::Uuid>,
    original: &IdempotencyKey,
) -> Result<GoalRequestKey, StorageError> {
    let goal = permit.goal().map(GoalHandle::into_inner).or(series);
    Ok(GoalRequestKey::Edit(GoalEditKey::new(
        prior.into_inner(),
        goal.ok_or(StorageError::NotFound)?,
        original.clone(),
    )))
}

/// The key of an edit whose version this transaction has not read.
async fn unread_edit_request_key(
    conn: &mut PgConnection,
    permit: &GoalEditPermit<'_>,
    prior: GoalId,
    original: &IdempotencyKey,
) -> Result<GoalRequestKey, StorageError> {
    let series = match permit.goal() {
        Some(_) => None,
        None => sqlx::query_scalar(
            "SELECT handle FROM proxiima_core.goal WHERE owner_id = $1 AND t = $2",
        )
        .bind(permit.owner().into_inner())
        .bind(prior.into_inner())
        .fetch_optional(&mut *conn)
        .await
        .map_err(map_err)?,
    };
    edit_request_key(permit, prior, series, original)
}

/// The version an edit of the series `goal` is made from: that of the stored
/// request it `repeats`, else the head (`Proxiima.Goals.editedVersion`). Read
/// in the lifecycle scope, as a repeated request is answered.
pub(crate) async fn edited_goal_version(
    pool: &sqlx::PgPool,
    owner_scope: Option<&OwnerScope>,
    goal: GoalHandle,
    repeats: Option<RepeatedGoalEdit<'_>>,
) -> Result<Option<GoalId>, StorageError> {
    let (sql, key) = match repeats {
        None => (
            "SELECT t FROM proxiima_core.goal_head WHERE handle = $1",
            None,
        ),
        Some(RepeatedGoalEdit::Edit(key)) => (
            "SELECT COALESCE(d.prior_goal_t, h.t)
               FROM proxiima_core.goal_head h
               LEFT JOIN proxiima_core.goal_replay_declaration d
                 ON d.owner_id = h.owner_id AND d.prior_handle = h.handle
                AND d.request_id = $2 AND d.edit_request
              WHERE h.handle = $1",
            Some(key),
        ),
        Some(RepeatedGoalEdit::Decompose(key)) => (
            "SELECT COALESCE(parent.t, h.t)
               FROM proxiima_core.goal_head h
               LEFT JOIN proxiima_core.goal_replay_declaration d
                 ON d.owner_id = h.owner_id AND d.request_id = $2 AND NOT d.edit_request
               LEFT JOIN proxiima_core.goal parent
                 ON parent.t = (d.declaration ->> 'parent_goal_id')::uuid
                AND parent.handle = h.handle
              WHERE h.handle = $1",
            Some(key),
        ),
    };
    let mut read = LifecycleRead::begin(pool, owner_scope).await?;
    let (connection, _) = read.parts();
    let mut query = sqlx::query_scalar::<_, uuid::Uuid>(sql).bind(goal.into_inner());
    if let Some(key) = key {
        query = query.bind(key.as_str());
    }
    let version = query.fetch_optional(connection).await.map_err(map_err)?;
    Ok(version.map(GoalId::new))
}

/// What a repeated request is answered, read in the lifecycle scope: its Goal
/// may be forgotten since, and the key still names what it wrote.
pub(crate) async fn resolve_goal_command_replay_on(
    conn: &mut PgConnection,
    req: GoalReplayRequest<'_, '_>,
    permit: &GoalEditPermit<'_>,
) -> Result<Option<GoalReplayOutcome>, StorageError> {
    let lifecycle = PgLifecycleScope::enter(&mut *conn).await?;
    let stored = stored_command_replay(&mut *conn, req, permit).await;
    lifecycle.finish(conn, stored).await
}

async fn stored_command_replay(
    conn: &mut PgConnection,
    req: GoalReplayRequest<'_, '_>,
    permit: &GoalEditPermit<'_>,
) -> Result<Option<GoalReplayOutcome>, StorageError> {
    match req {
        GoalReplayRequest::Create(req) => {
            let declaration = create_replay_declaration(req)?;
            resolve_goal_replay(
                conn,
                &req.draft.owner(),
                &GoalRequestKey::Caller(req.draft.request_id.clone()),
                &declaration,
            )
            .await
            .map(|outcome| outcome.map(GoalReplayOutcome::Goal))
        }
        GoalReplayRequest::Transition(req) => {
            let key =
                unread_edit_request_key(conn, permit, req.prior_goal_id, &req.request_id).await?;
            let declaration = transition_replay_declaration(req);
            resolve_goal_replay(conn, &req.owner, &key, &declaration)
                .await
                .map(|outcome| outcome.map(GoalReplayOutcome::Goal))
        }
        GoalReplayRequest::Achieve(req) => {
            let key =
                unread_edit_request_key(conn, permit, req.prior_goal_id, &req.request_id).await?;
            let declaration = achieve_replay_declaration(req);
            resolve_goal_replay(conn, &req.owner, &key, &declaration)
                .await
                .map(|outcome| outcome.map(GoalReplayOutcome::Goal))
        }
        GoalReplayRequest::Modify(req) => {
            let key =
                unread_edit_request_key(conn, permit, req.prior_goal_id, &req.request_id).await?;
            let declaration = modify_replay_declaration(req)?;
            resolve_goal_replay(conn, &req.owner, &key, &declaration)
                .await
                .map(|outcome| outcome.map(GoalReplayOutcome::Goal))
        }
        GoalReplayRequest::Decompose(req) => {
            let declarations = decompose_replay_declarations(req)?;
            resolve_decompose_replay_set(conn, req, &declarations)
                .await
                .map(|outcome| outcome.map(GoalReplayOutcome::Decompose))
        }
    }
}

/// `Proxiima.Goals.requestReplay`. Resolve after authority and before checking
/// mutable targets. An exact replay returns the original without a second write.
async fn resolve_goal_replay(
    conn: &mut PgConnection,
    owner: &OwnerId,
    request_id: &GoalRequestKey,
    declaration: &ReplayDeclaration,
) -> Result<Option<GoalWriteOutcome>, StorageError> {
    type Probe = (
        uuid::Uuid,
        uuid::Uuid,
        bool,
        Option<i32>,
        Option<bool>,
        Option<sqlx::types::Json<StoredDeclarationHead>>,
    );
    macro_rules! probe {
        ($space:tt) => {
            concat!(
                "SELECT g.t, g.handle, g.forgotten_at IS NOT NULL, d.edge_count,
                        d.declaration = $4::jsonb,
                        CASE WHEN d.declaration IS NOT NULL THEN
                          jsonb_build_object('version', d.declaration->'version', 'verb', d.declaration->'verb')
                        END",
                goal_request_join!($space)
            )
        };
    }
    let sql = match request_id {
        GoalRequestKey::Caller(_) => probe!(caller),
        GoalRequestKey::Edit(_) => probe!(edit),
    };
    let row: Option<Probe> = sqlx::query_as(sql)
        .bind(owner.into_inner())
        .bind(request_id.caller_key().as_str())
        .bind(request_id.series())
        .bind(sqlx::types::Json(declaration))
        .fetch_optional(&mut *conn)
        .await
        .map_err(map_err)?;
    let Some((goal_t, goal_handle, forgotten, edge_count, matches, stored)) = row else {
        return Ok(None);
    };
    let caller_key = request_id.caller_key();
    refuse_earlier_release(declaration, stored.as_deref(), caller_key)?;
    match judge(Some((goal_t, matches == Some(true))), caller_key) {
        Ok(KeyVerdict::Replay(t)) => {
            replay_outcome((t, goal_handle, forgotten), edge_count).map(Some)
        }
        Ok(KeyVerdict::Fresh) => Ok(None),
        Err(conflict) => Err(idempotency_conflict(&conflict.key, Some(conflict.existing))),
    }
}

/// The answer of a repeated request: the version it wrote, that version's
/// series, and whether the series is forgotten since.
fn replay_outcome(
    (goal_t, goal_handle, forgotten): (uuid::Uuid, uuid::Uuid, bool),
    edge_count: Option<i32>,
) -> Result<GoalWriteOutcome, StorageError> {
    let edge_count = edge_count
        .and_then(|count| usize::try_from(count).ok())
        .ok_or_else(|| internal("Goal replay declaration has invalid edge_count"))?;
    Ok(GoalWriteOutcome {
        goal_id: GoalId::new(goal_t),
        goal_handle: proxiima_core::goal_collaboration::GoalHandle::new(goal_handle),
        edge_count,
        idempotent_replay: true,
        forgotten,
    })
}

/// A Goal request this transaction serializes and judged new: it holds the
/// request key's lock, and no stored version answers the key. Only
/// [`judge_goal_request`] and [`judge_goal_requests`] make one, and a write
/// takes it, so each key is locked and judged once, before the write.
#[derive(Debug)]
pub(super) struct FreshGoalRequest {
    owner: OwnerId,
    key: GoalRequestKey,
    declaration: ReplayDeclaration,
}

/// What a Goal request is answered with.
pub(super) enum JudgedRequest<Stored, Fresh> {
    /// An earlier write already did it.
    Replay(Stored),
    /// Nothing did.
    Fresh(Fresh),
}

/// Lock one request's key, then judge it.
pub(super) async fn judge_goal_request(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    key: GoalRequestKey,
    declaration: ReplayDeclaration,
) -> Result<JudgedRequest<GoalWriteOutcome, FreshGoalRequest>, StorageError> {
    lock_goal_requests(tx, owner, &[&key]).await?;
    let lifecycle = PgLifecycleScope::enter(tx.as_mut()).await?;
    let stored = resolve_goal_replay(tx.as_mut(), owner, &key, &declaration).await;
    Ok(match lifecycle.finish(tx.as_mut(), stored).await? {
        Some(replay) => JudgedRequest::Replay(replay),
        None => JudgedRequest::Fresh(FreshGoalRequest {
            owner: *owner,
            key,
            declaration,
        }),
    })
}

/// Lock the keys of a decomposition's children, then judge them as one set:
/// one fresh request per child, in their order.
pub(super) async fn judge_goal_requests(
    tx: &mut Transaction<'_, Postgres>,
    req: &DecomposeGoalAtomicRequest<'_>,
) -> Result<JudgedRequest<DecomposeGoalOutcome, Vec<FreshGoalRequest>>, StorageError> {
    let declarations = decompose_replay_declarations(req)?;
    let keys: Vec<GoalRequestKey> = req
        .children
        .iter()
        .map(|child| GoalRequestKey::Caller(child.request_id.clone()))
        .collect();
    lock_goal_requests(tx, &req.owner, &keys.iter().collect::<Vec<_>>()).await?;
    let lifecycle = PgLifecycleScope::enter(tx.as_mut()).await?;
    let stored = resolve_decompose_replay_set(tx.as_mut(), req, &declarations).await;
    if let Some(replay) = lifecycle.finish(tx.as_mut(), stored).await? {
        return Ok(JudgedRequest::Replay(replay));
    }
    let fresh = keys.into_iter().zip(declarations);
    Ok(JudgedRequest::Fresh(
        fresh
            .map(|(key, declaration)| FreshGoalRequest {
                owner: req.owner,
                key,
                declaration,
            })
            .collect(),
    ))
}

/// Serialize on the request keys of a write before its replay probe, so a
/// retry that overlaps its first write waits for it and replays what it
/// committed; nothing a commit in between changes (a prerequisite's head, an
/// evidence target) can refuse it first. Keys are taken in one order, so two
/// decompositions that share children wait rather than deadlock.
///
/// The `proxiima-goal-request:` prefix keeps a key apart from the owner
/// fence, series handles and lifecycle keys; the key is hashed in the server
/// and neither id is logged.
async fn lock_goal_requests(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    keys: &[&GoalRequestKey],
) -> Result<(), StorageError> {
    let mut keys: Vec<(bool, Option<uuid::Uuid>, &str)> = keys
        .iter()
        .map(|key| (key.edit_request(), key.series(), key.caller_key().as_str()))
        .collect();
    keys.sort_unstable();
    keys.dedup();
    let edits: Vec<bool> = keys.iter().map(|key| key.0).collect();
    let series: Vec<Option<uuid::Uuid>> = keys.iter().map(|key| key.1).collect();
    let caller_keys: Vec<&str> = keys.iter().map(|key| key.2).collect();
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended(
                    'proxiima-goal-request:' || $1::text || ':' || edit::text || ':'
                    || COALESCE(series::text, '') || ':' || request_id, 0))
           FROM unnest($2::bool[], $3::uuid[], $4::text[]) AS k(edit, series, request_id)",
    )
    .bind(owner.into_inner())
    .bind(&edits)
    .bind(&series)
    .bind(&caller_keys)
    .execute(tx.as_mut())
    .await
    .map_err(map_err)?;
    Ok(())
}

impl FreshGoalRequest {
    pub(super) const fn key(&self) -> &GoalRequestKey {
        &self.key
    }

    /// Record what the request was answered with, for its exact retries.
    pub(super) async fn answer(
        self,
        tx: &mut Transaction<'_, Postgres>,
        outcome: &GoalWriteOutcome,
    ) -> Result<(), StorageError> {
        let edge_count = i32::try_from(outcome.edge_count)
            .map_err(|_| internal("Goal replay edge_count exceeds PostgreSQL integer"))?;
        sqlx::query(
            "INSERT INTO proxiima_core.goal_replay_declaration
                 (owner_id, edit_request, request_id, prior_goal_t, prior_handle,
                  goal_t, declaration, edge_count)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(self.owner.into_inner())
        .bind(self.key.edit_request())
        .bind(self.key.caller_key().as_str())
        .bind(self.key.prior())
        .bind(self.key.series())
        .bind(outcome.goal_id.into_inner())
        .bind(sqlx::types::Json(&self.declaration))
        .bind(edge_count)
        .execute(tx.as_mut())
        .await
        .map_err(map_err)?;
        Ok(())
    }
}

pub(super) fn idempotency_conflict(request_id: &str, existing: Option<uuid::Uuid>) -> StorageError {
    // The `Display` form is load-bearing: storage-level callers match on the
    // message `idempotency_conflict:{request_id}`. The engine matches the variant.
    StorageError::IdempotencyConflict {
        request_id: request_id.to_string(),
        existing,
    }
}

#[cfg(test)]
#[path = "replay_tests.rs"]
mod tests;
