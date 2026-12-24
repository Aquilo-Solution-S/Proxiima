use super::{AUTHORING_BODY_MAX, AUTHORING_TITLE_MAX};
use crate::MemoryKind;
use crate::catalog::validate_trimmed_len;
use crate::catalog::{Replay, ToolEffect};
use crate::protocol::tool as protocol_tool;
use crate::{
    DerivationIdentity, DerivedMemory, InputContractId, MemoryId, OperatorId, RevisedVersion,
    SeriesHandle,
};
use crate::{Tool, ToolCtx, ToolError};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::AgentDerivationV1;

use super::super::other_stores::{self, ResolvedMemory};

use super::util::{
    fingerprint_revised_version, normalize_tags, parse_idempotency_key, parse_revised_version,
};

pub(crate) const MAX_SOURCE_HANDLES: usize = crate::ledger!(Proxiima.Edges.maxDeriveSources);
const DERIVED_NAMESPACE: uuid::Uuid = uuid::Uuid::from_bytes([
    0x9d, 0xc1, 0x37, 0x10, 0x4f, 0xa6, 0x4c, 0x4e, 0x95, 0x73, 0xc8, 0x18, 0x9d, 0xfb, 0xa7, 0x40,
]);
const CORE_DERIVE_OPERATOR_NAMESPACE: uuid::Uuid = uuid::Uuid::from_bytes([
    0x37, 0x20, 0xd3, 0x2a, 0xa1, 0x92, 0x49, 0x8d, 0x8c, 0x46, 0x3f, 0xad, 0x61, 0x2d, 0x9a, 0x04,
]);
const CORE_DERIVE_INPUT_CONTRACT_NAMESPACE: uuid::Uuid = uuid::Uuid::from_bytes([
    0x3d, 0x1a, 0x60, 0x6d, 0x1c, 0xb9, 0x47, 0x0d, 0x9a, 0x49, 0x17, 0xb9, 0xe3, 0xef, 0xde, 0xaa,
]);

pub(crate) fn core_derive_operator_id(kind: DerivedKind) -> OperatorId {
    OperatorId::new(uuid::Uuid::new_v5(
        &CORE_DERIVE_OPERATOR_NAMESPACE,
        format!("{}:{}", protocol_tool::CORE_DERIVE, kind.as_str()).as_bytes(),
    ))
}

pub(crate) fn core_derive_input_contract_id(kind: DerivedKind) -> InputContractId {
    InputContractId::new(uuid::Uuid::new_v5(
        &CORE_DERIVE_INPUT_CONTRACT_NAMESPACE,
        format!(
            "{}:{}:source-memories-v1",
            protocol_tool::CORE_DERIVE,
            kind.as_str()
        )
        .as_bytes(),
    ))
}

pub(crate) async fn resolve_source_memory(
    ctx: &ToolCtx,
    handle: &str,
) -> Result<(MemoryId, MemoryKind), ToolError> {
    ctx.resolve_memory_with_kind(handle).await
}

/// The sources are nonempty and each one's class is admitted by the phase
/// that derives `kind`.
fn check_sources_admitted(
    kind: DerivedKind,
    sources: &[(MemoryId, MemoryKind)],
) -> Result<(), ToolError> {
    if sources.is_empty() {
        return Err(ToolError::InvalidInput(
            "source_handles must be nonempty".into(),
        ));
    }
    let admitted = crate::MemoryPinField::Origins.admitted(kind.entity_kind());
    if let Some((memory, class)) = sources
        .iter()
        .find(|(_memory_id, class)| !admitted.contains(&class.entity_kind()))
    {
        let admitted: Vec<_> = admitted.iter().map(|kind| kind.as_str()).collect();
        return Err(ToolError::LayeringViolation(format!(
            "{} cannot be derived from {} {}; name only {} sources",
            kind.as_str(),
            class.entity_kind().as_str(),
            memory.into_inner(),
            admitted.join(" or ")
        )));
    }
    Ok(())
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DeriveArgs {
    #[schemars(description = "Derived memory kind to author: Abstraction or Perspective.")]
    pub kind: DerivedKind,
    #[schemars(
        length(min = 1, max = AUTHORING_TITLE_MAX),
        description = "Short title, trimmed before the length check."
    )]
    pub title: String,
    #[schemars(
        length(min = 1, max = AUTHORING_BODY_MAX),
        description = "Body text, trimmed before the length check."
    )]
    pub body: String,
    #[serde(default)]
    #[schemars(
        length(max = super::util::MAX_TAGS),
        inner(length(min = 1, max = super::util::MAX_TAG_CHARS)),
        description = "Search tags; stored and matched lowercase."
    )]
    pub tags: Vec<String>,
    #[schemars(
        description = "At least one handle the new memory is made from: Facts or Abstractions, in any mix, for an Abstraction; Abstractions for a Perspective."
    )]
    pub source_handles: Vec<String>,
    #[serde(default)]
    #[schemars(
        length(max = 120),
        description = "Label of the model/agent authoring this, e.g. `example-model`. Omit for the host-supplied model id."
    )]
    pub model_id: Option<String>,
    #[schemars(
        length(min = 1, max = crate::IdempotencyKey::MAX_CHARS),
        description = "Optional key naming this one request: same key and content replays; changed content is `idempotency_conflict`. Omit to key on title, body, tags and sources. Use `supersedes` for a new version."
    )]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Optional memory handle of a live Abstraction or Perspective of the same kind to revise. Requires a new `idempotency_key`."
    )]
    pub supersedes: Option<String>,
    #[serde(default)]
    #[schemars(description = super::IF_HEAD_DOC)]
    pub if_head: bool,
    #[serde(default)]
    #[schemars(
        description = "Memory space key from core_memory_spaces. The new memory is authored in this space; source handles may be in other readable spaces."
    )]
    pub space: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Working Goal handle for scoped collaboration. Mutually exclusive with space."
    )]
    pub working_goal: Option<String>,
    #[serde(default)]
    #[schemars(description = super::LANGUAGE_DOC)]
    pub language: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Exact Goal version handles that guided this Perspective version; rejected for Abstraction."
    )]
    pub guided_by: Vec<String>,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
pub enum DerivedKind {
    Abstraction,
    Perspective,
}

impl DerivedKind {
    const fn memory_kind(self) -> MemoryKind {
        match self {
            Self::Abstraction => MemoryKind::Abstraction,
            Self::Perspective => MemoryKind::Perspective,
        }
    }

    const fn entity_kind(self) -> crate::EntityKind {
        match self {
            Self::Abstraction => crate::EntityKind::Abstraction,
            Self::Perspective => crate::EntityKind::Perspective,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Abstraction => "Abstraction",
            Self::Perspective => "Perspective",
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct DeriveOutput {
    pub handle: String,
    pub idempotent_replay: bool,
    /// Present (true) only on a replay of a memory that has been forgotten:
    /// the write was not repeated and the memory stays forgotten.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub forgotten: bool,
    /// The version this write displaced as its series head. Absent on a
    /// replay and on a series' first version.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub superseded: Option<String>,
    /// Number of index rows this write asserted. An edge has no handle
    /// to return: the row is `(source, target, kind)` and re-running the
    /// same derivation re-asserts the same rows.
    pub edge_count: usize,
    /// Present when this admission queued embedding work in its memory
    /// transaction. Admission never calls the provider; the memory is
    /// lexically findable before a drain makes its vectors available.
    /// Omitted for nonembeddable schemas, routes with no clients, and
    /// idempotent replays, which queue no new work.
    #[serde(skip_serializing_if = "core::ops::Not::not")]
    pub embedding_deferred: bool,
}

#[derive(Debug)]
pub struct DeriveTool;

impl Tool for DeriveTool {
    const OPEN_WORLD: bool = true;
    const NAME: &'static str = protocol_tool::CORE_DERIVE;
    const TITLE: &'static str = "Derive a memory";
    const DESCRIPTION: &'static str = "Author a memory made from others: an Abstraction \
         over Facts or Abstractions (a pattern), or a Perspective over Abstractions (a stance or \
         self-model). `source_handles` become its provenance.";
    // Idempotent by content: the derived memory id is folded from the
    // claim, so re-asserting it lands on one memory.
    const EFFECT: Option<ToolEffect> = Some(ToolEffect::Additive(Replay::Idempotent));
    type Args = DeriveArgs;
    type Output = DeriveOutput;

    fn call(
        ctx: ToolCtx,
        args: DeriveArgs,
    ) -> futures::future::BoxFuture<'static, Result<DeriveOutput, ToolError>> {
        Box::pin(derive_call(ctx, args))
    }
}

async fn resolve_derive_sources(
    ctx: &ToolCtx,
    source_handles: &[String],
    retained: &[(crate::MemoryId, MemoryKind)],
) -> Result<(Vec<(crate::MemoryId, MemoryKind)>, Vec<ResolvedMemory>), ToolError> {
    let resolved =
        other_stores::resolve_references_with_retained(ctx, source_handles, retained).await?;
    let sources = resolved
        .iter()
        .map(ResolvedMemory::classified)
        .collect::<Result<Vec<_>, _>>()?;
    if !resolved
        .iter()
        .any(|source| matches!(source, ResolvedMemory::Local(..)))
        && !resolved.is_empty()
    {
        return Err(ToolError::InvalidInput(
            "source_handles must include at least one memory of this store; memories of other stores only join local ones".into(),
        ));
    }
    Ok((sources, resolved))
}

fn resolve_guided_goals(
    ctx: &ToolCtx,
    kind: DerivedKind,
    handles: &[String],
) -> Result<Vec<crate::GoalId>, ToolError> {
    if matches!(kind, DerivedKind::Abstraction) && !handles.is_empty() {
        return Err(ToolError::InvalidInput(
            "guided_by is only valid for a Perspective".into(),
        ));
    }
    handles
        .iter()
        .map(|handle| ctx.resolve_goal(handle))
        .collect()
}

fn build_derived_memory(
    kind: DerivedKind,
    target: crate::MemoryTarget,
    destination: crate::MemoryDestination,
    plan: &DerivationPlan,
    origins: Vec<MemoryId>,
    identity: DerivationIdentity,
    guided_by: Vec<crate::GoalId>,
) -> Result<DerivedMemory, ToolError> {
    Ok(match kind {
        DerivedKind::Abstraction => DerivedMemory::abstraction(
            target,
            destination,
            plan.authored.body.clone(),
            plan.sidecar.clone(),
            origins,
            identity,
        )?,
        DerivedKind::Perspective => DerivedMemory::guided_perspective(
            target,
            destination,
            plan.authored.body.clone(),
            plan.sidecar.clone(),
            origins,
            identity,
            guided_by,
        )?,
    })
}

/// The sources as the call names them, split into this store's and other
/// stores': what the request ledger judges, read from the handles alone.
fn named_sources(
    store_number: u16,
    source_handles: &[String],
) -> Result<(Vec<MemoryId>, Vec<uuid::Uuid>), ToolError> {
    if source_handles.len() > MAX_SOURCE_HANDLES {
        return Err(ToolError::InvalidInput(format!(
            "source_handles must contain at most {MAX_SOURCE_HANDLES} handles"
        )));
    }
    let (mut local, mut external) = (Vec::new(), Vec::new());
    for raw in source_handles {
        let id = crate::catalog::parse_wire_uuid(raw)?;
        if crate::memory_store_number(id) == store_number {
            local.push(MemoryId::new(id));
        } else {
            external.push(id);
        }
    }
    Ok((local, external))
}

async fn derive_call(ctx: ToolCtx, args: DeriveArgs) -> Result<DeriveOutput, ToolError> {
    let destination = super::util::resolve_destination(
        &ctx,
        args.space.as_deref(),
        args.working_goal.as_deref(),
    )?;
    let supersedes = parse_revised_version(args.supersedes.as_deref(), args.if_head)?;
    let authored = authored_derivation(
        &ctx,
        DerivationFields {
            title: &args.title,
            body: &args.body,
            tags: &args.tags,
            model_id: args.model_id.as_deref(),
            idempotency_key: parse_idempotency_key(args.idempotency_key.as_deref())?,
        },
    )?;
    let guided_by = resolve_guided_goals(&ctx, args.kind, &args.guided_by)?;
    let (origins, external_ids) = named_sources(ctx.engine().store_number(), &args.source_handles)?;
    let request = derive_request_key(
        args.kind,
        &authored,
        &origins,
        &external_ids,
        supersedes,
        &guided_by,
    )?;
    // Goal work keys are judged under the Goal's permit, not the owner's.
    let replayable = match destination {
        crate::MemoryDestination::Owner(owner) if authored.idempotency_key.is_some() => Some(owner),
        _ => None,
    };
    let written = write_derivation(
        &ctx,
        &args,
        destination,
        supersedes,
        authored,
        guided_by,
        request.clone(),
    )
    .await;
    let outcome = match (written, replayable) {
        (Ok(outcome), _) => outcome,
        (Err(refusal), None) => return Err(refusal),
        (Err(refusal), Some(owner)) => {
            let kind = args.kind.memory_kind();
            ctx.engine()
                .replay_or(ctx.authz(), &owner, kind, Some(&request), refusal)
                .await?
        }
    };

    Ok(DeriveOutput {
        handle: outcome.memory_id.into_inner().to_string(),
        idempotent_replay: outcome.idempotent_replay,
        forgotten: outcome.forgotten,
        superseded: outcome.displaced.map(|head| head.into_inner().to_string()),
        edge_count: outcome.edge_count,
        embedding_deferred: outcome.embedding_deferred,
    })
}

/// Read what the write names, then admit it.
async fn write_derivation(
    ctx: &ToolCtx,
    args: &DeriveArgs,
    destination: crate::MemoryDestination,
    supersedes: Option<RevisedVersion>,
    authored: AuthoredDerivation,
    guided_by: Vec<crate::GoalId>,
    request: crate::RequestKey,
) -> Result<crate::DerivedMemoryOutcome, ToolError> {
    let engine = ctx.engine();
    let supersedes =
        resolve_supersedes(ctx, args.kind, args.idempotency_key.as_deref(), supersedes).await?;
    let retained = match supersedes {
        Some(revised) => engine
            .retained_revision_sources(
                ctx.authz(),
                destination,
                revised.memory_id(),
                args.kind.entity_kind(),
            )
            .await?
            .into_iter()
            .filter_map(|(id, kind)| MemoryKind::of(kind).map(|class| (id, class)))
            .collect::<Vec<_>>(),
        None => Vec::new(),
    };
    let (sources, resolved) = resolve_derive_sources(ctx, &args.source_handles, &retained).await?;
    let lexical_language = crate::lexical_language::resolve_lexical_language(
        args.language.as_deref(),
        &format!("{}\n{}", authored.title, authored.body),
    )
    .map_err(|err| ToolError::InvalidInput(err.to_string()))?;
    let origins = sources
        .iter()
        .map(|(id, _class)| *id)
        .filter(|id| crate::memory_store_number(id.into_inner()) == engine.store_number())
        .collect::<Vec<_>>();
    let external = resolved
        .into_iter()
        .filter_map(|source| match source {
            ResolvedMemory::Local(..) => None,
            ResolvedMemory::Remote(origin) => Some(origin),
        })
        .collect::<Vec<_>>();
    let identity = DerivationIdentity::new(
        core_derive_operator_id(args.kind),
        core_derive_input_contract_id(args.kind),
    );
    let planning_namespace = match destination {
        crate::MemoryDestination::Owner(owner) => owner.into_inner(),
        crate::MemoryDestination::WorkingGoal(goal) => goal_planning_namespace(ctx, goal),
    };
    let plan = plan_derivation(
        ctx,
        planning_namespace,
        args.kind,
        authored,
        &sources,
        &request,
    )?;
    let memory_id = plan.memory_id;
    let target = supersedes.map_or(
        crate::MemoryTarget::Series(SeriesHandle::new(memory_id.into_inner())),
        crate::MemoryTarget::from,
    );
    let memory = build_derived_memory(
        args.kind,
        target,
        destination,
        &plan,
        origins,
        identity,
        guided_by,
    )?
    .lexical_language(lexical_language)
    .external_origins(external)
    .request_key(request);
    Ok(engine.derive_memory(ctx.authz(), memory).await?)
}

/// What a `core_derive` request carries once it is validated: the authored
/// text, the operator label, and the tags, each in the exact form the write
/// stores and the idempotency key is derived from.
pub(crate) struct AuthoredDerivation {
    pub(crate) title: String,
    pub(crate) body: String,
    pub(crate) model_id: String,
    pub(crate) tags: Vec<String>,
    pub(crate) idempotency_key: Option<crate::IdempotencyKey>,
}

/// The raw, still-unvalidated authoring fields every derived-memory surface
/// carries. Borrowed rather than owned so a caller can hand over an arg
/// struct's fields without cloning them first; the arg structs themselves
/// stay per-surface because they are the `JsonSchema`-derived tool contract.
pub(crate) struct DerivationFields<'a> {
    pub(crate) title: &'a str,
    pub(crate) body: &'a str,
    pub(crate) tags: &'a [String],
    pub(crate) model_id: Option<&'a str>,
    pub(crate) idempotency_key: Option<crate::IdempotencyKey>,
}

/// Validate and normalize the authoring fields of a derived-memory write.
///
/// # Errors
///
/// Returns [`ToolError::InvalidInput`] when the title, body, operator
/// label, an idempotency key, or a tag is blank or over its cap.
pub(crate) fn authored_derivation(
    ctx: &ToolCtx,
    fields: DerivationFields<'_>,
) -> Result<AuthoredDerivation, ToolError> {
    let title = validate_trimmed_len("title", fields.title, AUTHORING_TITLE_MAX)?.to_string();
    let body = validate_trimmed_len("body", fields.body, AUTHORING_BODY_MAX)?.to_string();
    let model_id = ctx.operator_label(fields.model_id)?;
    let tags = normalize_tags(fields.tags.to_vec())?;
    Ok(AuthoredDerivation {
        title,
        body,
        model_id,
        tags,
        idempotency_key: fields.idempotency_key,
    })
}

/// Everything a derived-memory write needs that follows from the authored
/// content plus the declared sources, and nothing that follows from the
/// call site: the port (`Engine` vs `UnitOfWork`), `extra_refs`,
/// `supersedes`, the lexical language and the rendered output stay where
/// they are, because those genuinely differ between `core_derive` and
/// `core_episode_commit`.
pub(crate) struct DerivationPlan {
    pub(crate) memory_id: MemoryId,
    pub(crate) sidecar: AgentDerivationV1,
    pub(crate) authored: AuthoredDerivation,
}

/// Fold the authored content and the resolved sources into the identity
/// and sidecar of one derived write. The series is named by
/// the request key ([`derive_request_key`]): the caller's key, or for a
/// keyless write the content fingerprint the ledger judges it by, so the
/// series and the ledger cannot disagree about which write this is.
///
/// # Errors
///
/// Returns [`ToolError`] when `sources` are empty or name a class this
/// `kind` cannot be derived from — see [`check_sources_admitted`].
pub(crate) fn plan_derivation(
    ctx: &ToolCtx,
    planning_namespace: uuid::Uuid,
    kind: DerivedKind,
    authored: AuthoredDerivation,
    sources: &[(MemoryId, MemoryKind)],
    request: &crate::RequestKey,
) -> Result<DerivationPlan, ToolError> {
    check_sources_admitted(kind, sources)?;
    let memory_id = MemoryId::new(derived_memory_id(
        planning_namespace,
        kind.as_str(),
        request.key().as_str(),
    ));
    let sidecar = derivation_sidecar(ctx, &authored);
    Ok(DerivationPlan {
        memory_id,
        sidecar,
        authored,
    })
}

/// The typed sidecar this write stores beside the memory row. The sources
/// are the row's origins and nowhere else.
pub(crate) fn derivation_sidecar(
    ctx: &ToolCtx,
    authored: &AuthoredDerivation,
) -> AgentDerivationV1 {
    AgentDerivationV1 {
        title: authored.title.clone(),
        body: authored.body.clone(),
        tags: authored.tags.clone(),
        idempotency_key: authored
            .idempotency_key
            .as_ref()
            .map(|key| key.as_str().to_owned()),
        model_id: authored.model_id.clone(),
        client_name: ctx.caller().client_name.clone(),
        client_version: ctx.caller().client_version.clone(),
    }
}

pub(crate) async fn resolve_supersedes(
    ctx: &ToolCtx,
    kind: DerivedKind,
    idempotency_key: Option<&str>,
    supersedes: Option<RevisedVersion>,
) -> Result<Option<RevisedVersion>, ToolError> {
    let Some(revised) = supersedes else {
        return Ok(None);
    };
    if idempotency_key.is_none() {
        return Err(ToolError::InvalidInput(
            "supersedes requires a new idempotency_key".into(),
        ));
    }
    let (_, class) = ctx.resolve_memory_id_with_kind(revised.memory_id()).await?;
    if class != kind.memory_kind() {
        return Err(ToolError::InvalidInput(format!(
            "supersedes must name a live {} memory",
            kind.as_str()
        )));
    }
    Ok(Some(revised))
}

pub(crate) fn derive_request_key(
    kind: DerivedKind,
    authored: &AuthoredDerivation,
    origins: &[MemoryId],
    external_origins: &[uuid::Uuid],
    supersedes: Option<RevisedVersion>,
    guided_by: &[crate::GoalId],
) -> Result<crate::RequestKey, ToolError> {
    let scope = match kind {
        DerivedKind::Abstraction => crate::KeyScope::Abstraction,
        DerivedKind::Perspective => crate::KeyScope::Perspective,
    };
    let fp = fingerprint_derivation(
        scope,
        authored,
        origins,
        external_origins,
        supersedes,
        guided_by,
    );
    // An explicit request key wins over the content fingerprint.
    let key = match &authored.idempotency_key {
        Some(key) => key.clone(),
        None => crate::IdempotencyKey::new(fp.to_hex()).map_err(ToolError::InvalidInput)?,
    };
    Ok(crate::RequestKey::new(scope, key, fp))
}

/// Everything a derived write stores that a replay must match: title, body
/// and tags (the sidecar, which the storage replay proof never reads), the
/// kind, local and cross-store origins and `supersedes`. A keyless write is
/// keyed on it, so one body under two titles stays two writes.
fn fingerprint_derivation(
    scope: crate::KeyScope,
    authored: &AuthoredDerivation,
    origins: &[MemoryId],
    external_origins: &[uuid::Uuid],
    supersedes: Option<RevisedVersion>,
    guided_by: &[crate::GoalId],
) -> crate::ContentFingerprint {
    let fp = crate::ContentFingerprint::builder(scope)
        .text("title", &authored.title)
        .text("body", &authored.body)
        .tags(authored.tags.iter().map(String::as_str))
        .bytes("kind", scope.as_str().as_bytes())
        .uuid_set("origins", origins.iter().map(|id| id.into_inner()))
        .uuid_set("external_origins", external_origins.iter().copied());
    let fp = fingerprint_revised_version(fp, supersedes);
    let fp = if guided_by.is_empty() {
        fp.absent_uuid_set("guided_by")
    } else {
        fp.bytes("guided_by", &ordered_goal_ids(guided_by))
    };
    fp.absent_uuid_set("references").build()
}

/// The memory row preserves guidance order after de-duplication, so the
/// request fingerprint must do the same rather than using the set helper.
fn ordered_goal_ids(guided_by: &[crate::GoalId]) -> Vec<u8> {
    let mut ids = Vec::with_capacity(guided_by.len());
    for goal in guided_by {
        if !ids.contains(goal) {
            ids.push(*goal);
        }
    }
    let mut bytes = Vec::with_capacity(8 + ids.len() * 16);
    bytes.extend_from_slice(&(ids.len() as u64).to_be_bytes());
    for goal in ids {
        bytes.extend_from_slice(goal.into_inner().as_bytes());
    }
    bytes
}

fn derived_memory_id(namespace: uuid::Uuid, kind: &str, key: &str) -> uuid::Uuid {
    let mut buf = Vec::with_capacity(96 + key.len());
    buf.extend_from_slice(namespace.as_bytes());
    buf.push(0);
    buf.extend_from_slice(kind.as_bytes());
    buf.push(0);
    buf.extend_from_slice(key.as_bytes());
    uuid::Uuid::new_v5(&DERIVED_NAMESPACE, &buf)
}

pub(crate) fn goal_planning_namespace(ctx: &ToolCtx, goal: crate::GoalHandle) -> uuid::Uuid {
    let subject = ctx.authz().subject();
    let mut identity = ctx.owner().into_inner().as_bytes().to_vec();
    identity.extend_from_slice(goal.into_inner().as_bytes());
    identity.extend_from_slice(subject.into_inner().as_bytes());
    uuid::Uuid::new_v5(&DERIVED_NAMESPACE, &identity)
}

#[cfg(test)]
mod tests {
    use super::super::super::memory_spaces::test_ctx::ctx_for;
    use super::{AuthoredDerivation, DeriveArgs, DerivedKind, derivation_sidecar};
    use crate::{AgentDerivationV1, UserId};
    use uuid::Uuid;

    fn golden_authored(idempotency_key: Option<&str>) -> AuthoredDerivation {
        AuthoredDerivation {
            title: "Golden title".into(),
            body: "Golden body".into(),
            model_id: "example-model".into(),
            tags: vec!["alpha".into(), "beta".into()],
            idempotency_key: idempotency_key.map(|key| crate::IdempotencyKey::new(key).unwrap()),
        }
    }

    #[test]
    fn kind_accepts_only_the_wire_spelling() {
        let parse = |kind: &str| {
            serde_json::from_value::<DeriveArgs>(serde_json::json!({
                "kind": kind,
                "title": "t",
                "body": "b",
                "source_handles": ["00000000-0000-8000-8000-000000000001"],
            }))
        };
        assert!(matches!(
            parse("Abstraction").map(|args| args.kind),
            Ok(DerivedKind::Abstraction)
        ));
        assert!(matches!(
            parse("Perspective").map(|args| args.kind),
            Ok(DerivedKind::Perspective)
        ));
        for bad in [
            "abstraction",
            "ABSTRACTION",
            "perspective",
            "PERSPECTIVE",
            "Fact",
        ] {
            assert!(parse(bad).is_err(), "{bad} must be refused");
        }
    }

    /// Stored keys replay only while a request without `if_head` keeps this
    /// value.
    #[test]
    fn if_head_enters_the_fingerprint_only_when_it_is_set() {
        let [origin, prior] = [1, 2].map(|id| crate::MemoryId::new(Uuid::from_u128(id)));
        let fingerprint = |supersedes| {
            super::fingerprint_derivation(
                crate::KeyScope::Abstraction,
                &golden_authored(Some("explicit-key")),
                &[origin],
                &[],
                supersedes,
                &[],
            )
            .to_hex()
        };
        assert_eq!(
            fingerprint(Some(crate::RevisedVersion::Live(prior))),
            "f6e5c77286ee25b09fd39d499032d2a973933ab6723c8bd805f5092376a0365d"
        );
        assert_ne!(
            fingerprint(Some(crate::RevisedVersion::Head(prior))),
            fingerprint(Some(crate::RevisedVersion::Live(prior)))
        );
    }

    /// Pins the exact sidecar field set. `idempotency_key` holds the
    /// *explicit* key only: storing the auto-derived one instead would
    /// change the sidecar bytes of every key-less derivation.
    #[test]
    fn derivation_sidecar_stores_only_an_explicit_key() {
        let ctx = ctx_for(
            UserId::new(Uuid::parse_str("00000000-0000-0000-0000-000000000001").expect("uuid")),
            Vec::new(),
        );
        assert_eq!(
            derivation_sidecar(&ctx, &golden_authored(None)),
            AgentDerivationV1 {
                title: "Golden title".into(),
                body: "Golden body".into(),
                tags: vec!["alpha".into(), "beta".into()],
                idempotency_key: None,
                model_id: "example-model".into(),
                client_name: "test".into(),
                client_version: "0".into(),
            },
        );
        assert_eq!(
            derivation_sidecar(&ctx, &golden_authored(Some("explicit-key"))).idempotency_key,
            Some("explicit-key".to_string()),
        );
    }
}
