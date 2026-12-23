use super::Engine;
use super::embeddings::WriteRouteGuard;
use super::naming::{self, Naming};
use crate::authz::EngineAuthority;
use crate::edge::{EdgeEndpoint, MemoryPinField};
use crate::error::ProtocolError;
use crate::storage::{AuthorDerivedOutcome, AuthorDerivedRequest, StorageError};
#[cfg(test)]
use crate::storage_ports::OwnerWritePermit;
use crate::{
    AbstractionPayload, EntityId, EntityKind, InputContractId, MemoryId, MemoryKind, OperatorId,
    OperatorPhase, OwnerId, PerspectivePayload, SchemaId, SchemaVersion, SidecarPayload,
};
use crate::{MemoryOutputInvocation, OperatorInvocationManifest, OutputEdgeManifest};

pub(super) struct PreparedDerived<P = super::pipeline::WritePermit> {
    pub(super) write_permit: P,
    pub(super) owner: OwnerId,
    pub(super) memory_id: MemoryId,
    pub(super) kind: EntityKind,
    pub(super) text: String,
    pub(super) schema_id: SchemaId,
    pub(super) schema_version: SchemaVersion,
    pub(super) sidecar_payload: SidecarPayload,
    pub(super) supersedes: Option<RevisedVersion>,
    pub(super) lexical_language: Option<String>,
    pub(super) queued_spaces: crate::WriteSpaces,
    pub(super) origins: Vec<EdgeEndpoint>,
    pub(super) references: Vec<EdgeEndpoint>,
    pub(super) retained_pins: Option<crate::RetainedPins>,
    pub(super) guided_by: Vec<crate::GoalId>,
    pub(super) external_origins: Vec<uuid::Uuid>,
    pub(super) external_references: Vec<uuid::Uuid>,
    pub(super) request: Option<crate::verbs::idempotency::RequestKey>,
}

#[cfg(test)]
#[derive(Debug)]
struct RawDerivedTestRequest<'a> {
    pub memory_id: MemoryId,
    pub owner: OwnerId,
    pub kind: EntityKind,
    pub text: String,
    pub schema_id: SchemaId,
    pub schema_version: SchemaVersion,
    /// Named in the [`OperatorInvocationManifest`] this write's declared
    /// origins prove. Not persisted — no operator table exists.
    pub operator_id: OperatorId,
    /// Manifest input contract, same lifetime as `operator_id`.
    pub input_contract_id: InputContractId,
    pub sidecar_payload: SidecarPayload,
    /// What this memory was made from. Each entry becomes an `Origin`
    /// pin on this memory's own row, written in the same transaction.
    /// The writer names targets; it never names a kind.
    pub derived_from: &'a [EdgeEndpoint],
    /// Extra reference pins (write-act, visit). Merged with payload
    /// `references()`; empty for ordinary derives.
    pub extra_refs: &'a [MemoryId],
    /// Prior `t` of the series this write revises. The engine hands it to
    /// storage, which appends this write to the prior row's `handle` — a
    /// later `t` on the same series is what supersession is.
    pub supersedes: Option<RevisedVersion>,
    /// Text-search configuration to stamp on the derived row, resolved
    /// by [`crate::lexical_language::resolve_lexical_language`].
    /// [`crate::lexical_language::LEXICAL_LANGUAGE_DEPLOYMENT_DEFAULT`]
    /// asks for the deployment's configuration; `None` states no
    /// language, which a `LanguagePolicy::PerRow` schema refuses.
    pub lexical_language: Option<&'a str>,
}

#[cfg(test)]
impl RawDerivedTestRequest<'_> {
    pub(super) fn into_typed(self) -> Result<DerivedMemory, ProtocolError> {
        let origins = self
            .derived_from
            .iter()
            .map(|endpoint| {
                endpoint.memory_id().ok_or_else(|| {
                    ProtocolError::invalid_argument(
                        "origins",
                        "derivation origins must name memory rows; Goals are not knowledge",
                    )
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(DerivedMemory {
            target: self.supersedes.map_or(
                MemoryTarget::Series(SeriesHandle::new(self.memory_id.into_inner())),
                MemoryTarget::from,
            ),
            destination: self.owner.into(),
            text: self.text,
            sidecar_payload: self.sidecar_payload,
            identity: (!origins.is_empty()).then_some(DerivationIdentity::new(
                self.operator_id,
                self.input_contract_id,
            )),
            origins,
            extra_refs: self.extra_refs.to_vec(),
            guided_by: Vec::new(),
            lexical_language: self.lexical_language.map(str::to_owned),
            external_origins: Vec::new(),
            external_references: Vec::new(),
            request: None,
        })
    }
}

impl<P> PreparedDerived<P> {
    pub(super) fn storage_request(&self) -> AuthorDerivedRequest<'_> {
        AuthorDerivedRequest {
            memory_id: self.memory_id,
            owner: self.owner,
            kind: self.kind,
            text: self.text.clone(),
            schema_id: self.schema_id.clone(),
            schema_version: self.schema_version,
            sidecar_payload: self.sidecar_payload.clone(),
            supersedes: self.supersedes,
            lexical_language: self.lexical_language.as_deref(),
            queued_spaces: &self.queued_spaces,
            origins: &self.origins,
            references: &self.references,
            retained_pins: self.retained_pins.as_ref(),
            guided_by: &self.guided_by,
            external_origins: &self.external_origins,
            external_references: &self.external_references,
            request: self.request.clone(),
        }
    }
}

impl From<AuthorDerivedOutcome> for DerivedMemoryOutcome {
    fn from(outcome: AuthorDerivedOutcome) -> Self {
        Self {
            memory_id: outcome.memory_id,
            idempotent_replay: outcome.idempotent_replay,
            forgotten: outcome.forgotten,
            displaced: outcome.displaced,
            edge_count: outcome.edge_count,
            embedding_deferred: outcome.embedding_deferred,
        }
    }
}

/// The access kind of a derived memory's output kind.
fn access_kind(kind: EntityKind) -> Result<crate::MemoryKind, ProtocolError> {
    crate::MemoryKind::of(kind)
        .ok_or_else(|| ProtocolError::invalid_argument("kind", "a derived memory is no Goal"))
}

const ORIGIN_KINDS: &str = "an Abstraction needs Fact or Abstraction origins; a derived Perspective needs Abstraction origins";

fn derivation_phase(
    kind: EntityKind,
    origins: &[EdgeEndpoint],
) -> Result<OperatorPhase, ProtocolError> {
    let refusal = || ProtocolError::invalid_argument("origins", ORIGIN_KINDS);
    let phase = OperatorPhase::of_memory_output(kind).ok_or_else(refusal)?;
    // An Abstraction requires origins. A Perspective can be grounded through references.
    let empty_allowed = kind == EntityKind::Perspective;
    if (origins.is_empty() && !empty_allowed)
        || origins
            .iter()
            .any(|origin| !phase.admits_input(origin.kind()))
    {
        return Err(refusal());
    }
    Ok(phase)
}

/// The handles of `external`, each of a kind `phase` admits as an origin
/// beside the local `origins`. With no local origin (an interpretation) they
/// are subjects, which have no kind rule.
fn admitted_external_origins(
    phase: OperatorPhase,
    origins: &[EdgeEndpoint],
    external: &[crate::storage_ports::other_stores::ReadOrigin],
) -> Result<Vec<uuid::Uuid>, ProtocolError> {
    if !origins.is_empty()
        && let Some(off) = external
            .iter()
            .find(|origin| !phase.admits_input(origin.kind()))
    {
        return Err(ProtocolError::invalid_argument(
            "origins",
            format!("{} is a {:?}; {ORIGIN_KINDS}", off.handle(), off.kind()),
        ));
    }
    external
        .iter()
        .map(|origin| origin.pin_target("origins"))
        .collect()
}

/// Reject conflicting roles for one external pin in the same admission.
fn external_references(
    origins: &[uuid::Uuid],
    references: &[crate::storage_ports::other_stores::ReadOrigin],
) -> Result<Vec<uuid::Uuid>, ProtocolError> {
    let references: Vec<uuid::Uuid> = references
        .iter()
        .map(|reference| reference.pin_target("references"))
        .collect::<Result<_, _>>()?;
    if let Some(both) = references.iter().find(|id| origins.contains(id)) {
        return Err(ProtocolError::invalid_argument(
            "references",
            format!("{both} is both an origin and a reference of this memory"),
        ));
    }
    Ok(references)
}

fn validate_typed_invocation(
    memory: &DerivedMemory,
    output: MemoryId,
    kind: EntityKind,
    phase: OperatorPhase,
    origins: &[EdgeEndpoint],
) -> Result<(), StorageError> {
    // With no declared origins there is no operator invocation to validate.
    if origins.is_empty() {
        return Ok(());
    }
    let identity = memory.identity.ok_or_else(|| {
        StorageError::ConstraintViolation(
            "derivation requires an operator invocation identity".into(),
        )
    })?;
    let manifest = OperatorInvocationManifest::memory_output(MemoryOutputInvocation {
        phase,
        operator_id: identity.operator_id,
        input_contract_id: identity.input_contract_id,
        inputs: origins
            .iter()
            .map(|endpoint| (MemoryId::new(endpoint.entity_id()), endpoint.kind()))
            .collect(),
        output_memory_id: output,
        output_kind: kind,
        schema_id: memory.sidecar_payload.schema_id.clone(),
        schema_version: memory.sidecar_payload.schema_version,
        output_edges: origins
            .iter()
            .filter_map(|origin| origin.memory_id())
            .map(|id| OutputEdgeManifest::memory_to_memory(output, id))
            .collect(),
    });
    manifest
        .validate()
        .map_err(|err| StorageError::ConstraintViolation(err.to_string()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
/// Result of a typed derived-memory write.
pub struct DerivedMemoryOutcome {
    /// Persisted version t. Use this ID for reads, origins, and references.
    pub memory_id: MemoryId,
    pub idempotent_replay: bool,
    /// The replay matched a forgotten memory: nothing was written and it
    /// stays forgotten.
    pub forgotten: bool,
    /// The version this write displaced as its series head; `None` for a
    /// replay and for the first version of a series.
    pub displaced: Option<MemoryId>,
    /// Pins declared by this write (`origins` + `refs`). A count, not a
    /// list of handles: a pin has no id to hand back, and re-running the
    /// write re-asserts the same column values.
    pub edge_count: usize,
    /// This admission queued embedding work in its memory transaction.
    /// The vector becomes available after a drain. Nonembeddable schemas,
    /// routes with no clients, and idempotent replays report false.
    pub embedding_deferred: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
/// Stable series key. Storage allocates a separate `MemoryId` for each admitted version.
pub struct SeriesHandle(uuid::Uuid);
impl SeriesHandle {
    #[must_use]
    /// Wrap an existing deterministic key without changing its bytes.
    pub const fn new(inner: uuid::Uuid) -> Self {
        Self(inner)
    }
    #[must_use]
    pub const fn into_inner(self) -> uuid::Uuid {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Choose a new conclusion or a new version of an existing conclusion.
pub enum MemoryTarget {
    /// Create a series if absent; otherwise address that series. Matching
    /// owner/kind/schema/origins/refs replay the head; changed origins append a
    /// version. With unchanged origins, changed refs are a conflict.
    Series(SeriesHandle),
    /// Append to the prior row's series. Repeating a revision appends another version;
    /// it has no separate persisted request key. Origins remain required for derivations.
    Revision(MemoryId),
    /// As [`Self::Revision`], but only while the named version is the head of
    /// its series; otherwise nothing is written and the refusal,
    /// [`crate::ErrorCode::HeadMoved`], names the head.
    HeadRevision(MemoryId),
}

impl MemoryTarget {
    /// The version a revision names; `None` for a series.
    #[must_use]
    pub const fn revised(self) -> Option<RevisedVersion> {
        match self {
            Self::Series(_) => None,
            Self::Revision(version) => Some(RevisedVersion::Live(version)),
            Self::HeadRevision(version) => Some(RevisedVersion::Head(version)),
        }
    }
}

impl From<RevisedVersion> for MemoryTarget {
    fn from(revised: RevisedVersion) -> Self {
        match revised {
            RevisedVersion::Live(version) => Self::Revision(version),
            RevisedVersion::Head(version) => Self::HeadRevision(version),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// The version a revision names, and what it must be when the write commits.
pub enum RevisedVersion {
    /// Any live version of the series.
    Live(MemoryId),
    /// The head of the series (`Proxiima.Memory.RevisionAction`).
    Head(MemoryId),
}

impl RevisedVersion {
    #[must_use]
    pub const fn memory_id(self) -> MemoryId {
        match self {
            Self::Live(version) | Self::Head(version) => version,
        }
    }

    /// The version that must still be the head, when the revision requires it.
    #[must_use]
    pub const fn required_head(self) -> Option<MemoryId> {
        match self {
            Self::Live(_) => None,
            Self::Head(version) => Some(version),
        }
    }
}

#[derive(Debug, Clone, Copy)]
/// Identity of the operator and its input contract in the invocation witness.
pub struct DerivationIdentity {
    pub operator_id: OperatorId,
    pub input_contract_id: InputContractId,
}
impl DerivationIdentity {
    #[must_use]
    pub const fn new(operator_id: OperatorId, input_contract_id: InputContractId) -> Self {
        Self {
            operator_id,
            input_contract_id,
        }
    }
}

#[derive(Debug, Clone)]
/// A typed conclusion or interpretation; the engine resolves source kinds and authority.
/// Payload kind, schema, and provenance cannot be overwritten by consumers.
///
/// ```compile_fail
/// fn tamper(request: &mut proxiima_core::DerivedMemory) {
///     request.origins.clear();
///     let _ = &mut request.sidecar_payload;
/// }
/// ```
///
/// Guidance enters through the Perspective constructors. A caller cannot
/// attach it to an already-built Abstraction:
///
/// ```compile_fail
/// fn guide(request: &mut proxiima_core::DerivedMemory, goal: proxiima_core::GoalId) {
///     request.guided_by = vec![goal];
/// }
/// ```
pub struct DerivedMemory {
    pub(crate) target: MemoryTarget,
    pub(crate) destination: crate::MemoryDestination,
    pub(crate) text: String,
    pub(crate) sidecar_payload: SidecarPayload,
    pub(crate) origins: Vec<MemoryId>,
    pub(crate) identity: Option<DerivationIdentity>,
    pub(crate) extra_refs: Vec<MemoryId>,
    pub(crate) guided_by: Vec<crate::GoalId>,
    pub(crate) lexical_language: Option<String>,
    pub(crate) external_origins: Vec<crate::storage_ports::other_stores::ReadOrigin>,
    pub(crate) external_references: Vec<crate::storage_ports::other_stores::ReadOrigin>,
    pub(crate) request: Option<crate::verbs::idempotency::RequestKey>,
}

impl DerivedMemory {
    fn guided_by(goals: impl IntoIterator<Item = crate::GoalId>) -> Vec<crate::GoalId> {
        let mut out = Vec::new();
        for goal in goals {
            if !out.contains(&goal) {
                out.push(goal);
            }
        }
        out
    }
    fn output_kind(&self) -> Result<MemoryKind, ProtocolError> {
        match self.sidecar_payload.kind {
            crate::verbs::schema::PayloadKind::Abstraction => Ok(MemoryKind::Abstraction),
            crate::verbs::schema::PayloadKind::Perspective => Ok(MemoryKind::Perspective),
            _ => Err(ProtocolError::invalid_argument(
                "payload",
                "derived memory requires an Abstraction or Perspective payload",
            )),
        }
    }
    fn origins(
        origins: impl IntoIterator<Item = MemoryId>,
    ) -> Result<Vec<MemoryId>, ProtocolError> {
        let mut out = Vec::new();
        for id in origins {
            if !out.contains(&id) {
                out.push(id);
            }
        }
        if out.is_empty() {
            return Err(ProtocolError::invalid_argument(
                "origins",
                "derived memory requires at least one origin; revisions also need provenance",
            ));
        }
        Ok(out)
    }
    /// Create a conclusion from Facts or prior Abstractions. Source kinds are resolved by the engine.
    ///
    /// # Errors
    /// Rejects empty origins; revisions also require provenance.
    pub fn abstraction<P: AbstractionPayload>(
        target: MemoryTarget,
        destination: impl Into<crate::MemoryDestination>,
        text: impl Into<String>,
        payload: P,
        origins: impl IntoIterator<Item = MemoryId>,
        identity: DerivationIdentity,
    ) -> Result<Self, ProtocolError> {
        Ok(Self {
            target,
            destination: destination.into(),
            text: text.into(),
            sidecar_payload: SidecarPayload::abstraction(payload),
            origins: Self::origins(origins)?,
            identity: Some(identity),
            extra_refs: Vec::new(),
            guided_by: Vec::new(),
            lexical_language: Some(
                crate::lexical_language::LEXICAL_LANGUAGE_DEPLOYMENT_DEFAULT.to_owned(),
            ),
            external_origins: Vec::new(),
            external_references: Vec::new(),
            request: None,
        })
    }
    /// Create a Perspective derived from Abstractions.
    ///
    /// # Errors
    /// Rejects empty origins. Use `interpretation` for a judgment grounded only through references.
    pub fn perspective<P: PerspectivePayload>(
        target: MemoryTarget,
        destination: impl Into<crate::MemoryDestination>,
        text: impl Into<String>,
        payload: P,
        origins: impl IntoIterator<Item = MemoryId>,
        identity: DerivationIdentity,
    ) -> Result<Self, ProtocolError> {
        Self::guided_perspective(
            target,
            destination,
            text,
            payload,
            origins,
            identity,
            Vec::new(),
        )
    }

    /// Create a derived Perspective and record the exact Goal versions that
    /// guided this version.
    ///
    /// # Errors
    ///
    /// Returns `InvalidArgument` when the payload or origins do not satisfy
    /// the Perspective constructor's grounding requirements.
    pub fn guided_perspective<P: PerspectivePayload>(
        target: MemoryTarget,
        destination: impl Into<crate::MemoryDestination>,
        text: impl Into<String>,
        payload: P,
        origins: impl IntoIterator<Item = MemoryId>,
        identity: DerivationIdentity,
        guided_by: impl IntoIterator<Item = crate::GoalId>,
    ) -> Result<Self, ProtocolError> {
        Ok(Self {
            target,
            destination: destination.into(),
            text: text.into(),
            sidecar_payload: SidecarPayload::perspective(payload),
            origins: Self::origins(origins)?,
            identity: Some(identity),
            extra_refs: Vec::new(),
            guided_by: Self::guided_by(guided_by),
            lexical_language: Some(
                crate::lexical_language::LEXICAL_LANGUAGE_DEPLOYMENT_DEFAULT.to_owned(),
            ),
            external_origins: Vec::new(),
            external_references: Vec::new(),
            request: None,
        })
    }
    /// Create an origin-free Perspective grounded through its payload references.
    #[must_use]
    pub fn interpretation<P: PerspectivePayload>(
        target: MemoryTarget,
        destination: impl Into<crate::MemoryDestination>,
        text: impl Into<String>,
        payload: P,
    ) -> Self {
        Self::guided_interpretation(target, destination, text, payload, Vec::new())
    }

    /// Create an origin-free Perspective and record the exact Goal versions
    /// that guided this version.
    #[must_use]
    pub fn guided_interpretation<P: PerspectivePayload>(
        target: MemoryTarget,
        destination: impl Into<crate::MemoryDestination>,
        text: impl Into<String>,
        payload: P,
        guided_by: impl IntoIterator<Item = crate::GoalId>,
    ) -> Self {
        Self {
            target,
            destination: destination.into(),
            text: text.into(),
            sidecar_payload: SidecarPayload::perspective(payload),
            origins: Vec::new(),
            identity: None,
            extra_refs: Vec::new(),
            guided_by: Self::guided_by(guided_by),
            lexical_language: Some(
                crate::lexical_language::LEXICAL_LANGUAGE_DEPLOYMENT_DEFAULT.to_owned(),
            ),
            external_origins: Vec::new(),
            external_references: Vec::new(),
            request: None,
        }
    }
    /// Attach a tool `idempotency_key` request for the shared ledger.
    #[must_use]
    pub fn request_key(mut self, request: crate::verbs::idempotency::RequestKey) -> Self {
        self.request = Some(request);
        self
    }

    /// Add memories of other stores, each read through the other-stores
    /// port as the caller ([`OtherStoresService::read_origin`]); duplicates
    /// are removed. Beside local origins they are origins of any kind the
    /// derived kind admits and are recorded as `origin` edges. An interpretation's remote
    /// subjects are references instead: see [`Self::external_references`].
    ///
    /// [`OtherStoresService::read_origin`]: crate::storage_ports::other_stores::OtherStoresService::read_origin
    #[must_use]
    pub fn external_origins(
        mut self,
        origins: impl IntoIterator<Item = crate::storage_ports::other_stores::ReadOrigin>,
    ) -> Self {
        for origin in origins {
            if !self.external_origins.contains(&origin) {
                self.external_origins.push(origin);
            }
        }
        self
    }
    /// Add memories of other stores this memory refers to, read like
    /// [`Self::external_origins`]; duplicates are removed. They are recorded
    /// as `reference` edges: an interpretation's remote subjects, the
    /// counterpart of its local subject references (#480).
    #[must_use]
    pub fn external_references(
        mut self,
        references: impl IntoIterator<Item = crate::storage_ports::other_stores::ReadOrigin>,
    ) -> Self {
        for reference in references {
            if !self.external_references.contains(&reference) {
                self.external_references.push(reference);
            }
        }
        self
    }
    /// Add memory reference pins, distinct from derivation origins. Duplicates are removed.
    #[must_use]
    pub fn refs(mut self, refs: impl IntoIterator<Item = MemoryId>) -> Self {
        self.extra_refs.extend(refs);
        self
    }
    #[must_use]
    pub fn lexical_language(mut self, language: impl Into<String>) -> Self {
        self.lexical_language = Some(language.into());
        self
    }
}

impl Engine {
    /// Read each unique memory's stored kind after authorizing it, in request order.
    /// Forgotten memories use the same authorized kind stream as live ones.
    ///
    /// # Errors
    ///
    /// [`ProtocolError::source_not_found`] for the first id that is absent or unreadable, or an
    /// error when storage cannot resolve them.
    pub async fn memory_kinds<A>(
        &self,
        authority: &A,
        ids: &[MemoryId],
    ) -> Result<Vec<(MemoryId, EntityKind)>, ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        let mut seen = std::collections::HashSet::with_capacity(ids.len());
        let unique: Vec<MemoryId> = ids.iter().copied().filter(|id| seen.insert(*id)).collect();
        let permits = self.authorize_source_reads(authority, &unique).await?;
        Ok(unique
            .into_iter()
            .zip(permits)
            .map(|(id, permit)| (id, permit.kind()))
            .collect())
    }

    /// Resolve actual kinds after entry-read authorization; one kind read per home owner.
    pub(in crate::engine) async fn resolve_memory_targets<A>(
        &self,
        authority: &A,
        ids: &[MemoryId],
        session_kinds: &[(MemoryId, EntityKind)],
    ) -> Result<Vec<EdgeEndpoint>, ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        let mut resolved = std::collections::HashMap::new();
        let mut groups: Vec<(OwnerId, Vec<MemoryId>)> = Vec::new();
        let mut unique = Vec::new();
        let mut unwritten = Vec::new();
        for id in ids {
            if unique.contains(id) {
                continue;
            }
            unique.push(*id);
            // A UoW holds one immutable authority. Successful writes imply reads
            // of their actual kind (Role enforces write ceiling <= read ceiling).
            if let Some((_, kind)) = session_kinds.iter().find(|(seen, _)| seen == id) {
                resolved.insert(*id, *kind);
            } else {
                unwritten.push(*id);
            }
        }
        let permits = self.authorize_source_reads(authority, &unwritten).await?;
        for (id, permit) in unwritten.into_iter().zip(permits) {
            if let Some((_, group)) = groups.iter_mut().find(|(owner, _)| owner == permit.owner()) {
                group.push(id);
            } else {
                groups.push((*permit.owner(), vec![id]));
            }
        }
        for (owner, group) in groups {
            let scope = self.operation_authority(authority)?.authz().owner_scope();
            let kinds = self
                .load_required_memory_kinds(scope, &owner, &group)
                .await?;
            resolved.extend(group.into_iter().zip(kinds));
        }
        unique
            .into_iter()
            .map(|id| {
                resolved
                    .get(&id)
                    .copied()
                    .and_then(crate::MemoryKind::of)
                    .map(|kind| EdgeEndpoint::memory(kind, id))
                    .ok_or_else(|| {
                        ProtocolError::internal("authorized memory kind was not resolved")
                    })
            })
            .collect()
    }

    /// Forget one owned memory `t`: mark its row, delete what search and
    /// embedding derive from it, and move the series head off it.
    ///
    /// One-shot command-port: generic [`EngineAuthority`], including
    /// delegated workers. Multi-write forget lives on
    /// [`crate::UnitOfWork::forget`] (`AuthzContext` only). Both are
    /// legal; this is not a second spiice `Transaction`.
    ///
    /// # Errors
    ///
    /// Returns `Forbidden` when the context may write nothing on the owner,
    /// `NotFound` when `t` is absent or above the context's write limit, and
    /// storage errors from the forget transaction.
    pub async fn forget_memory<A>(
        &self,
        authority: &A,
        owner: OwnerId,
        memory_id: MemoryId,
    ) -> Result<(), ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        let write_permit = self.authorize_write_limit(authority, &owner).await?;
        self.forget_with(&write_permit, memory_id).await
    }

    /// [`Self::forget_memory`] in the memory's own space: its home among
    /// the owners `authz` writes. Any refusal of that home, a host write
    /// veto's included, answers as an absent `t` does.
    ///
    /// # Errors
    ///
    /// Returns `NotFound` alike for an absent `t` and for one outside what
    /// `authz` writes, and storage errors from the forget transaction.
    pub async fn forget_memory_in_its_space(
        &self,
        authz: &crate::AuthzContext,
        memory_id: MemoryId,
    ) -> Result<(), ProtocolError> {
        let write_permit = self.own_space_permit(authz, memory_id).await?;
        self.forget_with(&write_permit, memory_id).await
    }

    async fn forget_with(
        &self,
        write_permit: &super::pipeline::WritePermit,
        memory_id: MemoryId,
    ) -> Result<(), ProtocolError> {
        self.storage()
            .memory_authoring
            .memory_authoring
            .forget_memory(write_permit.owner_write_permit(), memory_id)
            .await
            .map_err(|err| {
                super::errors::map_write_storage_error(err, "memory", "memory not found")
            })
    }

    /// Restore one owned forgotten memory `t`: it is searchable, recallable
    /// and the head of its series again (unless a newer live version is).
    /// Restoring a live memory with a restorable schema is a no-op success.
    /// No object store is involved. Answers whether the memory came back:
    /// false for a memory that was live.
    ///
    /// The restored memory is queued for embedding in the spaces the
    /// Owner's route names now; a route error refuses the restore like any
    /// other write.
    ///
    /// # Errors
    ///
    /// Returns `Forbidden` when the context may write nothing on the owner,
    /// `NotFound` when `t` is absent or above the context's write limit, and
    /// storage errors from the restore transaction.
    pub async fn restore_memory<A>(
        &self,
        authority: &A,
        owner: OwnerId,
        memory_id: MemoryId,
    ) -> Result<bool, ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        let write_permit = self.authorize_write_limit(authority, &owner).await?;
        self.restore_with(&write_permit, memory_id).await
    }

    /// [`Self::restore_memory`] in the memory's own space: its home among
    /// the owners `authz` writes. Any refusal of that home, a host write
    /// veto's included, answers as an absent `t` does.
    ///
    /// # Errors
    ///
    /// Returns `NotFound` alike for an absent `t` and for one outside what
    /// `authz` writes, and storage errors from the restore transaction.
    pub async fn restore_memory_in_its_space(
        &self,
        authz: &crate::AuthzContext,
        memory_id: MemoryId,
    ) -> Result<bool, ProtocolError> {
        let write_permit = self.own_space_permit(authz, memory_id).await?;
        self.restore_with(&write_permit, memory_id).await
    }

    /// The write permit on memory `t`'s home, live or forgotten, among the
    /// owners `authz` writes. The caller named no space, so any refusal of
    /// that home, a kind above its write ceiling and a host veto's included,
    /// answers as an absent `t` does, before the write routes anything. The
    /// write checks the home and kind again under its lock, so a memory moved
    /// in between answers `NotFound` there.
    async fn own_space_permit(
        &self,
        authz: &crate::AuthzContext,
        memory_id: MemoryId,
    ) -> Result<super::pipeline::WritePermit, ProtocolError> {
        self.operation_authority(authz)?;
        // The memory is committed state: a context sealer's context is refused
        // before its home is looked up. Any other context answers as before.
        match authz.system_hold(&self.system_authority_binding) {
            Some(crate::authz::SystemHold::ContextSealer) => self.admit_system_citation(authz)?,
            Some(crate::authz::SystemHold::Witness) | None => {}
        }
        let absent = || ProtocolError::not_found("memory not found");
        let write = authz.writable_owners(MemoryKind::Fact);
        let (owner, kind, _) = self
            .storage()
            .access_admin
            .owner_access_read
            .visible_home_owner(authz.owner_scope(), EntityId::Memory(memory_id), &write)
            .await
            .map_err(|err| super::errors::internal_storage_error("visible_home_owner", &err))?
            .ok_or_else(absent)?;
        if !MemoryKind::of(kind).is_some_and(|kind| authz.may_write(&owner, kind)) {
            return Err(absent());
        }
        let authz = authz.clone().narrowed_to_owner(owner).ok_or_else(absent)?;
        self.authorize_write_limit(&authz, &owner)
            .await
            .map_err(|_| absent())
    }

    async fn restore_with(
        &self,
        write_permit: &super::pipeline::WritePermit,
        memory_id: MemoryId,
    ) -> Result<bool, ProtocolError> {
        // Route the Owner the permit resolved `owner` to: the memory is its.
        let (embedding_spaces, _write_guard) = self
            .write_route(write_permit.owner_write_permit().owner())
            .await?;
        self.storage()
            .memory_authoring
            .memory_authoring
            .restore_memory(
                write_permit.owner_write_permit(),
                memory_id,
                &embedding_spaces,
            )
            .await
            .map_err(|err| {
                super::errors::map_write_storage_error(err, "memory", "memory not found")
            })
    }

    /// Authorized graph-write verb for agent-authored derived memory.
    ///
    /// # Errors
    ///
    /// Returns `Forbidden` when the context cannot write the derived kind on
    /// the source owner or read an edge target; `InvalidArgument` when
    /// referenced memories are absent or edge shape validation fails; and
    /// `Internal` for storage failures.
    pub async fn derive_memory<A>(
        &self,
        authority: &A,
        memory: DerivedMemory,
    ) -> Result<DerivedMemoryOutcome, ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        if let crate::MemoryDestination::WorkingGoal(goal) = memory.destination {
            let operation = self.operation_authority(authority)?;
            return self.derive_goal_work(operation.authz(), goal, memory).await;
        }
        let (item, _write_guard) = self
            .prepare_derived_memory(authority, memory, &[], &[], None)
            .await?;
        let req = item.storage_request();
        let outcome = self
            .storage()
            .memory_authoring
            .memory_authoring
            .author_derived(
                &req,
                item.write_permit.owner_write_permit(),
                crate::storage_ports::OperatorWriteProof::new(),
            )
            .await
            .map_err(map_derived_storage_error)?;
        Ok(outcome.into())
    }

    /// Author or revise A/P work through one explicitly delegated Goal.
    /// The destination retains its durable owner and the work stays bound to
    /// this Goal; this permit cannot erase or transfer the series.
    ///
    /// # Errors
    /// Refuses destination mismatches, unreadable provenance, unbound revisions,
    /// inactive Goals, missing kind authority and stale grants at commit.
    async fn derive_goal_work(
        &self,
        authz: &crate::AuthzContext,
        goal: crate::GoalHandle,
        memory: DerivedMemory,
    ) -> Result<DerivedMemoryOutcome, ProtocolError> {
        let kind = memory.output_kind()?;
        let command = self
            .goal_command_permit(
                authz,
                goal,
                crate::authz::hooks::GoalCollaborationChange::AuthorWork,
            )
            .await?;
        let owner = command.controller();
        let permit = crate::GoalWorkPermit::new(command, kind, memory.target, authz.bound_reads());
        let (item, _write_guard) = self
            .prepare_derived_with_permit(authz, memory, &[], &[], owner, permit, None)
            .await?;
        let request = item.storage_request();
        self.storage()
            .goal_command
            .goal_collaboration
            .author_work_memory(
                &request,
                &item.write_permit,
                crate::storage_ports::OperatorWriteProof::new(),
            )
            .await
            .map(Into::into)
            .map_err(map_derived_storage_error)
    }

    /// Return only the exact memory pins sealed from a readable forked prior.
    /// The caller may use these identifiers to defer ordinary source reads;
    /// storage still rechecks the prior, owner, kind, and Goal fences when the
    /// revision is admitted.
    pub(crate) async fn retained_revision_sources(
        &self,
        authz: &crate::AuthzContext,
        destination: crate::MemoryDestination,
        prior: MemoryId,
        kind: EntityKind,
    ) -> Result<Vec<(MemoryId, EntityKind)>, ProtocolError> {
        let (scope, destination_owner) = match destination {
            crate::MemoryDestination::WorkingGoal(goal) => {
                let command = self
                    .goal_command_permit(
                        authz,
                        goal,
                        crate::authz::hooks::GoalCollaborationChange::AuthorWork,
                    )
                    .await?;
                let scope = command.scope().clone();
                (scope, command.controller())
            }
            crate::MemoryDestination::Owner(owner) => {
                let permit = self
                    .authorize_write(authz, &owner, access_kind(kind)?, Naming::Committed)
                    .await?;
                let scope = permit
                    .owner_scope()
                    .ok_or_else(|| ProtocolError::forbidden("owner scope required"))?
                    .clone();
                (scope, owner)
            }
        };
        let permit = crate::RevisionCopyPermit::new(scope, prior, destination_owner, kind);
        let Some(snapshot) = self
            .storage()
            .goal_command
            .goal_collaboration
            .revision_pins(&permit)
            .await
            .map_err(map_derived_storage_error)?
        else {
            return Ok(Vec::new());
        };
        if snapshot.owner != destination_owner || snapshot.kind.entity_kind() != kind {
            return Err(ProtocolError::forbidden("entry not found"));
        }
        let mut retained = Vec::new();
        for endpoint in snapshot.origins.iter().chain(snapshot.references.iter()) {
            let Some(id) = endpoint.memory_id() else {
                continue;
            };
            if !retained.iter().any(|(seen, _)| *seen == id) {
                retained.push((id, endpoint.kind()));
            }
        }
        Ok(retained)
    }

    // `Causa.perspective_guidance_valid`.
    async fn authorize_guidance<A>(
        &self,
        authority: &A,
        owner: &OwnerId,
        guided_by: &[crate::GoalId],
        session_goals: &[(crate::GoalId, OwnerId)],
    ) -> Result<Vec<crate::GoalId>, ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        for goal in guided_by {
            if let Some((_, target_owner)) = session_goals.iter().find(|(id, _)| id == goal) {
                if target_owner != owner {
                    return Err(ProtocolError::forbidden("entry not found"));
                }
            } else {
                let permit = self
                    .authorize_entry_read(authority, EntityId::Goal(*goal))
                    .await?;
                if permit.owner() != owner {
                    return Err(ProtocolError::forbidden("entry not found"));
                }
            }
        }
        Ok(guided_by.to_vec())
    }

    /// Shared authorization, provenance, references, and embedding
    /// preparation. The guard admits the item's queued spaces: hold it until
    /// the write commits ([`Self::write_route`]). A unit of work passes its
    /// open `session`, which may hold the pool's last connection: the route's
    /// minimum is read in it ([`Self::ingest_route_in`]).
    pub(super) async fn prepare_derived_memory<A>(
        &self,
        authority: &A,
        memory: DerivedMemory,
        session_kinds: &[(MemoryId, EntityKind)],
        session_goals: &[(crate::GoalId, OwnerId)],
        session: Option<&mut dyn crate::storage_ports::WriteSession>,
    ) -> Result<(PreparedDerived, WriteRouteGuard), ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        let kind = memory.output_kind()?;
        let crate::MemoryDestination::Owner(owner) = memory.destination else {
            return Err(ProtocolError::invalid_argument(
                "destination",
                "Goal work requires a standalone authoring transaction",
            ));
        };
        let write_permit = self
            .authorize_write(authority, &owner, kind, naming::derived(&memory))
            .await?;
        let owner = *write_permit.owner();
        self.prepare_derived_with_permit(
            authority,
            memory,
            session_kinds,
            session_goals,
            owner,
            write_permit,
            session,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn prepare_derived_with_permit<A, P>(
        &self,
        authority: &A,
        memory: DerivedMemory,
        session_kinds: &[(MemoryId, EntityKind)],
        session_goals: &[(crate::GoalId, OwnerId)],
        owner: OwnerId,
        write_permit: P,
        session: Option<&mut dyn crate::storage_ports::WriteSession>,
    ) -> Result<(PreparedDerived<P>, WriteRouteGuard), ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        let memory_kind = memory.output_kind()?;
        let kind = memory_kind.entity_kind();
        let supersedes = memory.target.revised();
        let prior = supersedes.map(RevisedVersion::memory_id);
        let memory_id = match memory.target {
            MemoryTarget::Series(handle) => MemoryId::new(handle.into_inner()),
            // Storage resolves the prior row's handle. This private draft key is
            // unused for series selection and must not pretend to be the prior t.
            MemoryTarget::Revision(_) | MemoryTarget::HeadRevision(_) => {
                MemoryId::new(crate::new_memory_uuid(self.store_number()))
            }
        };
        let retained_pins = if let Some(prior) = prior {
            let scope = self
                .operation_authority(authority)?
                .authz()
                .owner_scope()
                .ok_or_else(|| ProtocolError::forbidden("owner scope required"))?;
            let permit = crate::RevisionCopyPermit::new(scope.clone(), prior, owner, kind);
            self.storage()
                .goal_command
                .goal_collaboration
                .revision_pins(&permit)
                .await
                .map_err(map_derived_storage_error)?
                .map(crate::RetainedPins::seal)
        } else {
            None
        };
        if let Some(prior) = prior {
            self.validate_derived_revision(
                authority,
                owner,
                kind,
                prior,
                session_kinds,
                retained_pins.as_ref(),
            )
            .await?;
        }
        let retained_kinds = retained_pins
            .as_ref()
            .into_iter()
            .flat_map(|pins| pins.origins().iter())
            .filter_map(|endpoint| endpoint.memory_id().map(|id| (id, endpoint.kind())));
        let resolution_kinds = session_kinds
            .iter()
            .copied()
            .chain(retained_kinds)
            .collect::<Vec<_>>();
        let origins = self
            .resolve_memory_targets(authority, &memory.origins, &resolution_kinds)
            .await?;
        let phase = derivation_phase(kind, &origins)?;
        let external_origins =
            admitted_external_origins(phase, &origins, &memory.external_origins)?;
        let external_references =
            external_references(&external_origins, &memory.external_references)?;
        let references = self
            .prepare_derived_references(authority, &memory, session_kinds, retained_pins.as_ref())
            .await?;
        let guided_by = if !MemoryPinField::GuidedBy.admitted(kind).is_empty() {
            self.authorize_guidance(authority, &owner, &memory.guided_by, session_goals)
                .await?
        } else if memory.guided_by.is_empty() {
            Vec::new()
        } else {
            return Err(ProtocolError::invalid_argument(
                "guided_by",
                "only a Perspective can record Goal guidance",
            ));
        };
        validate_typed_invocation(&memory, memory_id, kind, phase, &origins)
            .map_err(map_derived_storage_error)?;
        let schema = memory.sidecar_payload.schema_id.as_str();
        let (queued_spaces, write_route_guard) = self
            .embedding_spaces_for_write_in(&owner, schema, session)
            .await?;
        let prepared = PreparedDerived {
            owner,
            write_permit,
            memory_id,
            kind,
            text: memory.text,
            schema_id: memory.sidecar_payload.schema_id.clone(),
            schema_version: memory.sidecar_payload.schema_version,
            sidecar_payload: memory.sidecar_payload,
            supersedes,
            lexical_language: memory.lexical_language,
            queued_spaces,
            origins,
            references,
            retained_pins,
            external_origins,
            external_references,
            guided_by,
            request: memory.request,
        };
        Ok((prepared, write_route_guard))
    }

    async fn prepare_derived_references<A: EngineAuthority + ?Sized>(
        &self,
        authority: &A,
        memory: &DerivedMemory,
        session_kinds: &[(MemoryId, EntityKind)],
        retained: Option<&crate::RetainedPins>,
    ) -> Result<Vec<EdgeEndpoint>, ProtocolError> {
        let declared = memory.sidecar_payload.references();
        let ids = declared
            .iter()
            .filter_map(|reference| reference.target.memory_id())
            .chain(memory.extra_refs.iter().copied())
            .collect::<Vec<_>>();
        let retained_ids = retained
            .into_iter()
            .flat_map(|pins| pins.references().iter())
            .filter_map(|endpoint| endpoint.memory_id())
            .collect::<std::collections::HashSet<_>>();
        let retained_declared = retained
            .into_iter()
            .flat_map(|pins| pins.references().iter().copied())
            .filter(|endpoint| endpoint.memory_id().is_some_and(|id| ids.contains(&id)))
            .collect::<Vec<_>>();
        let ids = ids
            .into_iter()
            .filter(|id| !retained_ids.contains(id))
            .collect::<Vec<_>>();
        let mut resolved = self
            .resolve_memory_targets(authority, &ids, session_kinds)
            .await?;
        resolved.extend(retained_declared);
        let mut references = Vec::new();
        for reference in declared {
            // Each declared pin resolves to the exact version it names, of the kind it declares.
            let target = match reference.target.entity() {
                crate::EntityRef::Memory(id) => {
                    let actual = resolved
                        .iter()
                        .find(|target| target.memory_id() == Some(id))
                        .ok_or_else(|| {
                            ProtocolError::internal("declared memory reference was not resolved")
                        })?;
                    if actual.kind() != reference.target.kind() {
                        return Err(ProtocolError::invalid_argument(
                            "references",
                            format!(
                                "reference {} declares {}, but the readable target is {}",
                                reference.field,
                                reference.target.kind().as_str(),
                                actual.kind().as_str(),
                            ),
                        ));
                    }
                    *actual
                }
                crate::EntityRef::Goal(id) => {
                    self.authorize_entry_read(authority, EntityId::Goal(id))
                        .await?;
                    EdgeEndpoint::goal(id)
                }
            };
            if !references.contains(&target) {
                references.push(target);
            }
        }
        for target in resolved {
            if !references.contains(&target) {
                references.push(target);
            }
        }
        Ok(references)
    }

    async fn validate_derived_revision<A: EngineAuthority + ?Sized>(
        &self,
        authority: &A,
        owner: OwnerId,
        kind: EntityKind,
        prior: MemoryId,
        session_kinds: &[(MemoryId, EntityKind)],
        retained: Option<&crate::RetainedPins>,
    ) -> Result<(), ProtocolError> {
        let prior_kind = if let Some((_, kind)) = session_kinds.iter().find(|(id, _)| *id == prior)
        {
            // The transaction's head check enforces same owner/schema as well.
            *kind
        } else if retained.is_some_and(|pins| {
            pins.prior() == prior && pins.owner() == owner && pins.kind().entity_kind() == kind
        }) {
            kind
        } else {
            let permit = self
                .authorize_entry_read(authority, EntityId::Memory(prior))
                .await?;
            if permit.owner() != &owner {
                return Err(ProtocolError::forbidden(
                    "revision target must belong to the destination owner",
                ));
            }
            self.load_required_memory_kind(
                self.operation_authority(authority)?.authz().owner_scope(),
                permit.owner(),
                prior,
            )
            .await?
        };
        if prior_kind != kind {
            return Err(ProtocolError::invalid_argument(
                "target",
                "revision must retain the prior memory kind and schema",
            ));
        }
        Ok(())
    }

    /// Test-only adapter for recording the raw storage/proof boundary.
    /// Like typed admission, it queues work without requesting a vector.
    ///
    /// # Errors
    /// Returns validation, routing-policy, or atomic storage errors.
    #[cfg(test)]
    async fn author_derived(
        &self,
        permit: &OwnerWritePermit,
        req: RawDerivedTestRequest<'_>,
        references: &[EdgeEndpoint],
    ) -> Result<AuthorDerivedOutcome, StorageError> {
        validate_operator_memory_invocation_request(&req)?;
        let (queued_spaces, _write_guard) = self
            .embedding_spaces_for_write(&req.owner, req.schema_id.as_str())
            .await
            .map_err(|err| StorageError::Internal(err.to_string()))?;

        let storage_req = AuthorDerivedRequest {
            memory_id: req.memory_id,
            owner: req.owner,
            kind: req.kind,
            text: req.text,
            schema_id: req.schema_id,
            schema_version: req.schema_version,
            sidecar_payload: req.sidecar_payload,
            // Supersession is a later `t` on the same series, not an
            // edge and not a column: storage resolves the prior row's
            // handle and appends to it inside the same transaction.
            supersedes: req.supersedes,
            lexical_language: req.lexical_language,
            queued_spaces: &queued_spaces,
            origins: req.derived_from,
            references,
            retained_pins: None,
            external_origins: &[],
            external_references: &[],
            guided_by: &[],
            request: None,
        };
        self.storage()
            .memory_authoring
            .memory_authoring
            .author_derived(
                &storage_req,
                permit,
                crate::storage_ports::OperatorWriteProof::new(),
            )
            .await
    }

    pub(in crate::engine) async fn load_required_memory_kind(
        &self,
        scope: Option<&crate::OwnerScope>,
        owner: &OwnerId,
        memory_id: MemoryId,
    ) -> Result<EntityKind, ProtocolError> {
        let mut kinds = self
            .load_required_memory_kinds(scope, owner, &[memory_id])
            .await?;
        Ok(kinds.remove(0))
    }

    pub(in crate::engine) async fn load_required_memory_kinds(
        &self,
        scope: Option<&crate::OwnerScope>,
        owner: &OwnerId,
        memory_ids: &[MemoryId],
    ) -> Result<Vec<EntityKind>, ProtocolError> {
        if memory_ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows = self
            .storage()
            .memory_authoring
            .memory_authoring
            .load_memory_kinds(scope, owner, memory_ids)
            .await
            .map_err(|err| ProtocolError::internal(err.to_string()))?;
        let by_id = rows
            .into_iter()
            .map(|row| (row.memory_id, row.kind))
            .collect::<std::collections::HashMap<_, _>>();
        memory_ids
            .iter()
            .map(|memory_id| {
                // `Proxiima.Edges.pinAdmissionWitness`, of which a source the caller names is the
                // fresh case (`Proxiima.Edges.a_named_source_is_kept_on_the_fresh_witness`): a
                // forgotten id is refused as an absent one
                // (`Proxiima.Edges.refusal_discloses_no_existence`).
                by_id
                    .get(memory_id)
                    .copied()
                    .ok_or_else(|| ProtocolError::source_not_found(*memory_id))
            })
            .collect()
    }
}

/// Validate every chunk before storage can publish an embedding version.
pub(in crate::engine) fn space_vectors(
    bound: &crate::embedding::BoundEmbeddingClient,
    vectors: Vec<Vec<f32>>,
) -> Result<Vec<crate::SpaceVector>, StorageError> {
    if vectors.is_empty() {
        return Err(StorageError::ConstraintViolation(
            "embedding version needs at least one chunk".into(),
        ));
    }
    vectors
        .into_iter()
        .map(|vector| space_vector(bound, vector))
        .collect()
}

/// A vector the client returned, in its space. A width other than the one
/// the client declared is a misconfiguration, never the input's fault.
pub(in crate::engine) fn space_vector(
    bound: &crate::embedding::BoundEmbeddingClient,
    vector: Vec<f32>,
) -> Result<crate::SpaceVector, StorageError> {
    bound
        .vector(vector)
        .map_err(|err| StorageError::ConstraintViolation(err.to_string()))
}

#[cfg(test)]
fn validate_operator_memory_invocation_request(
    req: &RawDerivedTestRequest<'_>,
) -> Result<(), StorageError> {
    // A write without derivation inputs may ground through payload references.
    if req.derived_from.is_empty() {
        return Ok(());
    }

    let mut inputs = Vec::with_capacity(req.derived_from.len());
    let mut output_edges = Vec::with_capacity(req.derived_from.len());
    for origin in req.derived_from {
        let Some(target_memory_id) = origin.memory_id() else {
            return Err(StorageError::ConstraintViolation(
                "an operator provenance origin must name a memory row".into(),
            ));
        };
        inputs.push((target_memory_id, origin.kind()));
        output_edges.push(OutputEdgeManifest::memory_to_memory(
            req.memory_id,
            target_memory_id,
        ));
    }
    let manifest = OperatorInvocationManifest::memory_output(MemoryOutputInvocation {
        phase: OperatorPhase::of_memory_output(req.kind).ok_or_else(|| {
            StorageError::ConstraintViolation("a derived memory kind has no operator phase".into())
        })?,
        operator_id: req.operator_id,
        input_contract_id: req.input_contract_id,
        inputs,
        output_memory_id: req.memory_id,
        output_kind: req.kind,
        schema_id: req.schema_id.clone(),
        schema_version: req.schema_version,
        output_edges,
    });
    manifest
        .validate()
        .map_err(|err| StorageError::ConstraintViolation(err.to_string()))
}

/// Maps `author_derived`'s raw storage error onto the public `ProtocolError`
/// surface. `ConstraintViolation`/`Conflict` are caller-fixable (a
/// malformed operator invocation manifest, an idempotent-replay proof
/// mismatch) and must surface as `InvalidArgument`, not `Internal`.
pub(in crate::engine) fn map_derived_storage_error(err: StorageError) -> ProtocolError {
    super::errors::map_write_storage_error(
        err,
        "operator_invocation",
        "operator invocation referenced row not found",
    )
}

#[cfg(test)]
#[path = "memory_authoring_tests.rs"]
mod tests;
