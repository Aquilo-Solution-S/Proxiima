use super::Engine;
use super::embeddings::WriteRouteGuard;
use super::naming::{self, Naming};
use crate::MemoryKind;
use crate::SchemaVersion;
use crate::StorageError;
use crate::authz::EngineAuthority;
use crate::edge::EdgeEndpoint;
use crate::error::ProtocolError;
use crate::storage_ports::OwnerWritePermit;
use crate::verbs::fact_ingest::{
    AuthorizedCitation, AuthorizedFactCore, AuthorizedFactWrite, AuthorizedInlineCitedObject,
    AuthorizedNodeLinks, AuthorizedTurns, FactIngestOutcome, FactWriteCommand,
    InlineCitedObjectDraft, Turn, TurnConflict, TurnOutcome, check_occurred_at,
};
use crate::verbs::idempotency::KeySpace;
use crate::verbs::schema::{PayloadKind, ProtocolPayload, SchemaInfo};
use crate::{EntityKind, FactPayload as _, MemoryId, OwnerId, SidecarPayload};

/// Why a set of conversation turns was not stored.
#[derive(Debug)]
pub(crate) struct TurnsRefused {
    /// The turn the refusal is about; `None` when it is about all of them.
    pub(crate) turn: Option<usize>,
    pub(crate) refusal: ProtocolError,
}

impl TurnsRefused {
    const fn of(turn: usize, refusal: ProtocolError) -> Self {
        Self {
            turn: Some(turn),
            refusal,
        }
    }
}

impl From<ProtocolError> for TurnsRefused {
    fn from(refusal: ProtocolError) -> Self {
        Self {
            turn: None,
            refusal,
        }
    }
}

/// Capture only the values which can select a natural series; body replay semantics are unchanged.
fn bind_fact_natural_key(
    registry: &crate::SpiiceRegistryFrozen,
    draft: &FactWriteCommand,
    sidecars: &[SidecarPayload],
) -> Result<Option<crate::NaturalKeySnapshot>, ProtocolError> {
    if draft.handle.is_some() {
        return Ok(None);
    }
    let declaration = registry
        .natural_key_declaration(PayloadKind::Fact, &draft.schema_id, draft.schema_version)
        .ok_or_else(|| {
            ProtocolError::internal("registered Fact is missing its typed key declaration")
        })?;
    if declaration.is_empty() {
        return Ok(None);
    }
    let mut matches = sidecars.iter().filter(|payload| {
        payload.kind == PayloadKind::Fact
            && payload.schema_id == draft.schema_id
            && payload.schema_version == draft.schema_version
    });
    let payload = matches.next().ok_or_else(|| {
        ProtocolError::invalid_argument(
            "sidecars",
            "automatic natural-key selection requires a matching typed Fact payload",
        )
    })?;
    if matches.next().is_some() {
        return Err(ProtocolError::invalid_argument(
            "sidecars",
            "natural-key binding requires exactly one matching typed Fact payload",
        ));
    }
    declaration.capture(payload).map(Some).ok_or_else(|| {
        ProtocolError::invalid_argument(
            "sidecars",
            "typed Fact payload does not match the registered natural-key declaration",
        )
    })
}

/// The one check every Fact authorization path runs on the draft before it
/// mints a witness: the draft is a Fact, its receipt key does not take the
/// shape of a context sealer's derived key (so no writer claims one
/// beforehand), and its writer-given occurrence time is admitted against
/// this host's clock and stored in the form storage keeps
/// ([`check_occurred_at`]).
fn normalize_fact_draft(draft: &mut FactWriteCommand) -> Result<(), ProtocolError> {
    if draft.kind != crate::MemoryKind::Fact {
        return Err(ProtocolError::invalid_argument(
            "kind",
            "Fact ingest requires a Fact source",
        ));
    }
    // `Proxiima.Authentication.systemHoldGrants` at `sharedKeys`.
    if let Some(key) = &draft.ingest_key {
        match KeySpace::of_stored(key) {
            KeySpace::Shared => {}
            KeySpace::ContextSealer => {
                return Err(ProtocolError::invalid_argument(
                    "ingest_key",
                    KeySpace::reserved_reason("ingest_key"),
                ));
            }
        }
    }
    if let Some(occurred_at) = draft.occurred_at {
        draft.occurred_at = Some(check_occurred_at(
            occurred_at,
            time::OffsetDateTime::now_utc(),
        )?);
    }
    Ok(())
}

impl Engine {
    /// Authorize + schema-validate + owner-stamp a Fact write,
    /// returning a witness required by the sidecar-ingest primitive.
    /// Does NOT write.
    ///
    /// # Errors
    ///
    /// Returns `Forbidden` when the context cannot resolve exactly one owner it
    /// may write Facts on; `UnknownSchema` when the Fact schema or provided
    /// citation schemas are not registered; `InvalidArgument` when the
    /// draft's `occurred_at` lies more than [`crate::OCCURRED_AT_FUTURE_BOUND`]
    /// in the future.
    pub async fn authorize_fact_ingest<A>(
        &self,
        authority: &A,
        draft: FactWriteCommand,
        sidecars: &[SidecarPayload],
    ) -> Result<AuthorizedFactWrite, ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        self.authorize_fact_ingest_visible(authority, draft, sidecars, &[], &[])
            .await
    }

    /// [`Self::authorize_fact_ingest`] treating `session_visible` memory
    /// ids as already read-checked (written earlier in the same [`UnitOfWork`]).
    pub(in crate::engine) async fn authorize_fact_ingest_visible<A>(
        &self,
        authority: &A,
        draft: FactWriteCommand,
        sidecars: &[SidecarPayload],
        session_visible: &[MemoryId],
        session_visible_kinds: &[(MemoryId, EntityKind)],
    ) -> Result<AuthorizedFactWrite, ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        // `Proxiima.Admission.factOwnerOrder`.
        let owner = self.single_fact_write_owner(authority)?;
        let naming = naming::fact_draft(
            &draft,
            self.declares_natural_key(&draft.schema_id, draft.schema_version),
        );
        let permit = self
            .authorize_write(authority, &owner, MemoryKind::Fact, naming)
            .await?;
        self.authorize_fact_ingest_permitted_visible(
            authority,
            permit,
            draft,
            sidecars,
            session_visible,
            session_visible_kinds,
        )
        .await
    }

    /// Shared normalization for the ownerless protocol and owner-explicit typed API.
    pub(in crate::engine) async fn authorize_fact_ingest_permitted_visible<
        A: EngineAuthority + ?Sized,
    >(
        &self,
        authority: &A,
        permit: super::pipeline::WritePermit,
        mut draft: FactWriteCommand,
        sidecars: &[SidecarPayload],
        session_visible: &[MemoryId],
        session_visible_kinds: &[(MemoryId, EntityKind)],
    ) -> Result<AuthorizedFactWrite, ProtocolError> {
        normalize_fact_draft(&mut draft)?;
        let fact_info = self.fact_schema_info(&draft.schema_id, draft.schema_version)?;
        let fact_sidecar_table = fact_info.sidecar_table.clone();
        let fact_natural_key_columns = fact_info.natural_key_columns.clone();
        if let Some(citation) = &draft.citation {
            self.ensure_fact_ingest_schema(
                &citation.object.schema_id,
                citation.object.schema_version,
            )?;
        }
        let links = self
            .authorize_fact_node_links(
                authority,
                &draft,
                sidecars,
                session_visible,
                session_visible_kinds,
            )
            .await?;
        let natural_key_values = bind_fact_natural_key(&self.registry, &draft, sidecars)?;
        let publication =
            self.resolve_publication(authority, fact_info, *permit.owner(), sidecars)?;
        Ok(AuthorizedFactWrite::new(
            AuthorizedFactCore::new(
                permit,
                draft,
                fact_sidecar_table,
                fact_natural_key_columns,
                sidecars.to_vec(),
                links,
            )
            .with_natural_key_values(natural_key_values)
            .with_publication(publication),
            AuthorizedCitation::None,
        ))
    }

    /// Authorize + schema-validate + owner-stamp a Fact with a typed
    /// inline cited object. Does NOT write.
    ///
    /// # Errors
    ///
    /// Returns `Forbidden` when the context cannot resolve exactly one owner it
    /// may write Facts on; `UnknownSchema` when any schema is absent for the
    /// required kind; `InvalidArgument` when JSON payload validation fails or
    /// the draft's `occurred_at` lies more than
    /// [`crate::OCCURRED_AT_FUTURE_BOUND`] in the future; or `Internal` when
    /// the cited object produces no content hash.
    pub async fn authorize_fact_with_citation<A>(
        &self,
        authority: &A,
        draft: FactWriteCommand,
        cited_object: InlineCitedObjectDraft,
        sidecars: &[SidecarPayload],
    ) -> Result<AuthorizedFactWrite, ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        let (core, object) = self
            .authorize_inline_cited_fact(authority, draft, cited_object, sidecars)
            .await?;
        Ok(AuthorizedFactWrite::new(
            core,
            AuthorizedCitation::Inline {
                object: Box::new(object),
                upload_completion: None,
            },
        ))
    }

    /// [`Self::authorize_fact_with_citation`] before its citation is settled:
    /// the upload verb completes its upload row with the same write.
    pub(in crate::engine) async fn authorize_inline_cited_fact<A>(
        &self,
        authority: &A,
        mut draft: FactWriteCommand,
        cited_object: InlineCitedObjectDraft,
        sidecars: &[SidecarPayload],
    ) -> Result<(AuthorizedFactCore, AuthorizedInlineCitedObject), ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        let owner = self.single_fact_write_owner(authority)?;
        // A cited Fact names its cited object, as a draft citation does
        // (`naming::fact_draft`).
        let permit = self
            .authorize_write(authority, &owner, MemoryKind::Fact, Naming::Committed)
            .await?;
        normalize_fact_draft(&mut draft)?;

        // `Proxiima.Admission.factIngressValidation`: inline citation JSON comes from the caller.
        let fact_info = self.fact_schema_info(&draft.schema_id, draft.schema_version)?;
        let fact_sidecar_table = fact_info.sidecar_table.clone();
        let fact_natural_key_columns = fact_info.natural_key_columns.clone();
        let cited_object = self.authorize_inline_citation(cited_object)?;
        let links = self
            .authorize_fact_node_links(authority, &draft, sidecars, &[], &[])
            .await?;

        let natural_key_values = bind_fact_natural_key(&self.registry, &draft, sidecars)?;
        let publication =
            self.resolve_publication(authority, fact_info, *permit.owner(), sidecars)?;
        Ok((
            AuthorizedFactCore::new(
                permit,
                draft,
                fact_sidecar_table,
                fact_natural_key_columns,
                sidecars.to_vec(),
                links,
            )
            .with_natural_key_values(natural_key_values)
            .with_publication(publication),
            cited_object,
        ))
    }

    /// Authorize + schema-validate + owner-stamp a Fact that cites an
    /// ALREADY-STORED cited object by id. Does NOT write, and does not
    /// resolve the referenced object — existence and owner of the stored
    /// row are storage's check, inside the same transaction that writes
    /// the Fact (no TOCTOU window).
    ///
    /// # Errors
    ///
    /// Returns `Forbidden` when the context cannot resolve exactly one
    /// owner it may write Facts on; `UnknownSchema` when the Fact
    /// schema is absent for the required kind; or `InvalidArgument` when the
    /// draft's `occurred_at` lies more than [`crate::OCCURRED_AT_FUTURE_BOUND`]
    /// in the future.
    pub async fn authorize_fact_with_citation_by_ref<A>(
        &self,
        authority: &A,
        mut draft: FactWriteCommand,
        cited_object_id: uuid::Uuid,
        sidecars: &[SidecarPayload],
    ) -> Result<AuthorizedFactWrite, ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        let owner = self.single_fact_write_owner(authority)?;
        let permit = self
            .authorize_write(authority, &owner, MemoryKind::Fact, Naming::Committed)
            .await?;
        normalize_fact_draft(&mut draft)?;
        let fact_info = self.fact_schema_info(&draft.schema_id, draft.schema_version)?;
        let fact_sidecar_table = fact_info.sidecar_table.clone();
        let fact_natural_key_columns = fact_info.natural_key_columns.clone();
        let links = self
            .authorize_fact_node_links(authority, &draft, sidecars, &[], &[])
            .await?;

        let natural_key_values = bind_fact_natural_key(&self.registry, &draft, sidecars)?;
        let publication =
            self.resolve_publication(authority, fact_info, *permit.owner(), sidecars)?;
        Ok(AuthorizedFactWrite::new(
            AuthorizedFactCore::new(
                permit,
                draft,
                fact_sidecar_table,
                fact_natural_key_columns,
                sidecars.to_vec(),
                links,
            )
            .with_natural_key_values(natural_key_values)
            .with_publication(publication),
            AuthorizedCitation::Reference(cited_object_id),
        ))
    }

    /// Resolve typed payload references and explicit Fact references before minting the carrier.
    async fn authorize_fact_node_links<A>(
        &self,
        authority: &A,
        draft: &FactWriteCommand,
        sidecars: &[SidecarPayload],
        session_visible: &[MemoryId],
        session_visible_kinds: &[(MemoryId, EntityKind)],
    ) -> Result<AuthorizedNodeLinks, ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        let declared: Vec<_> = sidecars
            .iter()
            .flat_map(SidecarPayload::references)
            .collect();
        let typed_references: Vec<EdgeEndpoint> = declared
            .into_iter()
            .map(|reference| reference.target)
            .fold(Vec::new(), |mut references, target| {
                if !references.contains(&target) {
                    references.push(target);
                }
                references
            });
        let raw_references: Vec<EdgeEndpoint> = draft
            .refs
            .iter()
            .copied()
            .map(|id| EdgeEndpoint::memory(crate::MemoryKind::Fact, MemoryId::new(id)))
            .fold(Vec::new(), |mut references, target| {
                if !references.contains(&target) {
                    references.push(target);
                }
                references
            });
        if !draft.refs.is_empty() && !typed_references.is_empty() {
            let typed_ids: Vec<_> = typed_references
                .iter()
                .map(|reference| reference.entity_id())
                .fold(Vec::new(), |mut ids, id| {
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                    ids
                });
            let raw_ids: Vec<_> = raw_references
                .iter()
                .map(|reference| reference.entity_id())
                .collect();
            if typed_ids != raw_ids {
                return Err(ProtocolError::invalid_argument(
                    "refs",
                    "raw Fact references must equal the payload-declared references",
                ));
            }
        }
        let references = if typed_references.is_empty() {
            raw_references
        } else {
            typed_references
        };
        let additional = self
            .authorize_fact_link_targets(
                authority,
                &draft.additional_references,
                "additional_references",
                session_visible,
                session_visible_kinds,
            )
            .await?;
        let mut references = self
            .authorize_fact_link_targets(
                authority,
                &references,
                "references",
                session_visible,
                session_visible_kinds,
            )
            .await?;
        for target in additional {
            if !references.contains(&target) {
                references.push(target);
            }
        }
        // `Causa.principle_1_fact_has_no_origins`.
        Ok(AuthorizedNodeLinks::new(Vec::new(), references))
    }

    async fn authorize_fact_link_targets<A>(
        &self,
        authority: &A,
        targets: &[EdgeEndpoint],
        field: &str,
        session_visible: &[MemoryId],
        session_visible_kinds: &[(MemoryId, EntityKind)],
    ) -> Result<Vec<EdgeEndpoint>, ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        let mut out: Vec<EdgeEndpoint> = Vec::with_capacity(targets.len());
        // Kind comparison is deferred out of the admission loop and grouped
        // under the permit owner that admitted each target: one kind load per
        // owner, not one per target. A Vec and not a map because the order a
        // caller met the owners is the order their mismatches surface.
        let mut deferred_kinds: Vec<(OwnerId, Vec<(MemoryId, EntityKind)>)> = Vec::new();
        for target in targets {
            // A repeated declaration names the same endpoint, and the first
            // occurrence already admitted it. Skipping here and not at the
            // push below keeps a duplicate out of admission: each distinct
            // target is checked once.
            if out.contains(target) {
                continue;
            }
            match target.entity() {
                crate::EntityRef::Memory(memory_id) if session_visible.contains(&memory_id) => {
                    let actual = session_visible_kinds
                        .iter()
                        .find_map(|(id, kind)| (*id == memory_id).then_some(*kind))
                        .ok_or_else(|| {
                            ProtocolError::internal(
                                "session-visible Fact reference is missing its stored kind",
                            )
                        })?;
                    if actual != target.kind() {
                        return Err(ProtocolError::invalid_argument(
                            field,
                            format!(
                                "declared target kind {} does not match stored kind {}",
                                target.kind().as_str(),
                                actual.as_str()
                            ),
                        ));
                    }
                }
                crate::EntityRef::Memory(memory_id) => {
                    // A reference the write declares is a source: refused by name.
                    let permit = self
                        .authorize_source_reads(authority, &[memory_id])
                        .await?
                        .remove(0);
                    let owner = *permit.owner();
                    match deferred_kinds
                        .iter_mut()
                        .find(|(admitted, _)| *admitted == owner)
                    {
                        Some((_, declared)) => declared.push((memory_id, target.kind())),
                        None => deferred_kinds.push((owner, vec![(memory_id, target.kind())])),
                    }
                }
                crate::EntityRef::Goal(goal_id) => {
                    self.authorize_entry_read(authority, crate::EntityId::Goal(goal_id))
                        .await?;
                }
            }
            out.push(*target);
        }
        for (owner, declared) in &deferred_kinds {
            let memory_ids: Vec<MemoryId> = declared.iter().map(|(id, _)| *id).collect();
            let stored = self
                .load_required_memory_kinds(
                    self.operation_authority(authority)?.authz().owner_scope(),
                    owner,
                    &memory_ids,
                )
                .await?;
            for ((_, target_kind), actual) in declared.iter().zip(stored) {
                if actual != *target_kind {
                    return Err(ProtocolError::invalid_argument(
                        field,
                        format!(
                            "declared target kind {} does not match stored kind {}",
                            target_kind.as_str(),
                            actual.as_str()
                        ),
                    ));
                }
            }
        }
        Ok(out)
    }

    /// The one owner a Fact write resolves to when the command names none.
    pub(in crate::engine) fn single_fact_write_owner<A>(
        &self,
        authority: &A,
    ) -> Result<OwnerId, ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        let authz = self.operation_authority(authority)?.authz();
        let owners = authz.writable_owners(MemoryKind::Fact);
        match owners.as_slice() {
            [owner] => Ok(*owner),
            [] => Err(ProtocolError::forbidden(
                "requires Fact write on this owner",
            )),
            _ => Err(ProtocolError::invalid_argument(
                "owner",
                "FactWriteCommand is ownerless; authorization must resolve exactly one writable owner",
            )),
        }
    }

    /// Spaces a new memory of `schema_id` owned by `owner` is queued for:
    /// the route's current and next spaces, unless the schema has no embed unit.
    /// Fact and derived admission share this registry and routing-policy boundary;
    /// selecting spaces never requests a provider vector.
    ///
    /// # Errors
    ///
    /// `Internal` when the host cannot route `owner`: the write fails
    /// rather than landing without the job that would make it searchable.
    /// [`Self::embedding_spaces_for_write`] for the owner and schema an authorized Fact write names.
    /// A unit of work passes its open `session` ([`Self::ingest_route_in`]).
    pub(in crate::engine) async fn embedding_spaces_for_fact(
        &self,
        permit: &OwnerWritePermit,
        draft: &FactWriteCommand,
        session: Option<&mut dyn crate::storage_ports::WriteSession>,
    ) -> Result<(crate::WriteSpaces, WriteRouteGuard), ProtocolError> {
        self.embedding_spaces_for_write_in(permit.owner(), draft.schema_id.as_str(), session)
            .await
    }

    /// The guard admits the write: hold it until the write commits
    /// ([`Self::write_route`]).
    /// `Proxiima.Embeddings.writeSpaces` and `Proxiima.Embeddings.schemaEmbeddable`.
    pub(in crate::engine) async fn embedding_spaces_for_write(
        &self,
        owner: &OwnerId,
        schema_id: &str,
    ) -> Result<(crate::WriteSpaces, WriteRouteGuard), ProtocolError> {
        self.embedding_spaces_for_write_in(owner, schema_id, None)
            .await
    }

    pub(in crate::engine) async fn embedding_spaces_for_write_in(
        &self,
        owner: &OwnerId,
        schema_id: &str,
        session: Option<&mut dyn crate::storage_ports::WriteSession>,
    ) -> Result<(crate::WriteSpaces, WriteRouteGuard), ProtocolError> {
        if !self.registry().schema_is_embeddable(schema_id) {
            return Ok((
                crate::WriteSpaces::declined(),
                self.embedding_control.admit_write(*owner),
            ));
        }
        self.ingest_route_in(owner, session).await
    }

    /// Persist an already-authorized Fact with its typed sidecars and the
    /// citation its authorization settled ([`AuthorizedCitation`]), queued
    /// for the engine's embedding spaces unless the schema declines a vector.
    ///
    /// # Errors
    ///
    /// Returns caller-fixable storage rejections (concurrent citation, a
    /// missing or foreign cited object) as `InvalidArgument` and
    /// infrastructure faults as `Internal`.
    pub async fn ingest_authorized_fact(
        &self,
        authorized: &AuthorizedFactWrite,
    ) -> Result<FactIngestOutcome, ProtocolError> {
        self.ingest_authorized_fact_in_storage(authorized)
            .await?
            .map_err(super::errors::map_fact_ingest_error)
    }

    /// [`Self::ingest_authorized_fact`] with the storage refusal unmapped, for
    /// the upload verb, which refreshes a stale reuse proposal.
    pub(in crate::engine) async fn ingest_authorized_fact_in_storage(
        &self,
        authorized: &AuthorizedFactWrite,
    ) -> Result<Result<FactIngestOutcome, StorageError>, ProtocolError> {
        let permit = authorized.owner_write_permit();
        self.validate_write_permit(permit)?;
        let fact_ingest = &self.storage().ingest.fact_ingest;
        self.in_write_spaces(
            permit.owner(),
            authorized.draft().schema_id.as_str(),
            |spaces| async move {
                fact_ingest
                    .ingest_authorized_fact(authorized, &spaces)
                    .await
            },
        )
        .await
    }

    /// Run `write`, one storage transaction of a new `schema_id` memory of
    /// `owner`, with the spaces its memories are queued for.
    async fn in_write_spaces<T, F>(
        &self,
        owner: &OwnerId,
        schema_id: &str,
        write: impl Fn(crate::WriteSpaces) -> F,
    ) -> Result<Result<T, StorageError>, ProtocolError>
    where
        F: Future<Output = Result<T, StorageError>>,
    {
        // The write's own transaction checks the Owner's minimum revision
        // under its lock, so the route this process holds needs no read of
        // that minimum first. One below it is refused with nothing written,
        // and the write runs again as any other route does.
        if let Some((spaces, _write_guard)) = self.held_write_spaces(owner, schema_id).await? {
            match write(spaces).await {
                Err(StorageError::RouteRevisionStale(_)) => {}
                outcome => return Ok(outcome),
            }
        }
        let (spaces, _write_guard) = self.embedding_spaces_for_write(owner, schema_id).await?;
        Ok(write(spaces).await)
    }

    /// Store conversation `turns` of `owner` in one transaction: one outcome
    /// per turn in their order, or nothing stored. A turn its person erased
    /// stays away and the others are stored (`Proxiima.Erased.answers`).
    ///
    /// # Errors
    ///
    /// `Forbidden` when the context may not write Facts on `owner`; a turn's
    /// own refusal, which names it, when it occurred too far in the future or
    /// its idempotency key names other content; otherwise storage faults.
    pub(crate) async fn record_turns<A>(
        &self,
        authority: &A,
        owner: OwnerId,
        turns: Vec<Turn>,
    ) -> Result<Vec<TurnOutcome>, TurnsRefused>
    where
        A: EngineAuthority + ?Sized,
    {
        // `Proxiima.Admission.factOwnerOrder`. A turn's key is judged among
        // its writer's keys, and a turn names nothing committed.
        let permit = self
            .authorize_write(authority, &owner, MemoryKind::Fact, Naming::NewEntries)
            .await?;
        let turns = AuthorizedTurns::new(permit, turns, normalize_fact_draft)
            .map_err(|(turn, refusal)| TurnsRefused::of(turn, refusal))?;
        self.validate_write_permit(turns.owner_write_permit())?;
        let (fact_ingest, turns) = (&self.storage().ingest.fact_ingest, &turns);
        self.in_write_spaces(&owner, crate::UtteranceV1::SCHEMA_ID, |spaces| async move {
            fact_ingest.ingest_turns(turns, &spaces).await
        })
        .await?
        .map_err(super::errors::map_fact_ingest_error)?
        .map_err(|TurnConflict { turn, conflict }| {
            TurnsRefused::of(turn, super::errors::map_fact_ingest_error(conflict.into()))
        })
    }

    fn authorize_inline_citation(
        &self,
        cited_object: InlineCitedObjectDraft,
    ) -> Result<AuthorizedInlineCitedObject, ProtocolError> {
        let (_cited_object_info, cited_object_payload) = self.ingest_protocol_payload(
            &cited_object.schema_id,
            cited_object.schema_version,
            PayloadKind::CitedObject,
            &cited_object.payload_bytes,
            "cited_object.payload_bytes",
        )?;
        let content_hash = cited_object_payload.content_hash.ok_or_else(|| {
            ProtocolError::internal(format!(
                "cited object schema {} v{} did not produce a content hash",
                cited_object.schema_id.as_str(),
                cited_object.schema_version.into_inner(),
            ))
        })?;
        Ok(AuthorizedInlineCitedObject::new(
            cited_object.schema_id,
            cited_object.schema_version,
            content_hash,
            cited_object_payload.sidecar_payload,
        ))
    }

    fn ensure_fact_ingest_schema(
        &self,
        schema_id: &crate::SchemaId,
        schema_version: SchemaVersion,
    ) -> Result<(), ProtocolError> {
        if self.registry.lookup(schema_id, schema_version).is_none() {
            return Err(ProtocolError::unknown_schema(
                schema_id.as_str(),
                schema_version.into_inner(),
            ));
        }
        Ok(())
    }

    /// Resolve the publication plan a Fact admission must capture, or
    /// `None` when its schema is not listenable.
    ///
    /// Everything the envelope needs that is NOT the `t` storage mints is
    /// bound here, at authorization time, in the one place that holds all
    /// three inputs: the frozen schema declaration, the deployment's
    /// configured source, and the authenticated edge's trusted model
    /// identity. In particular the model label is
    /// [`crate::AuthzContext::trusted_model_id`] and never the caller's
    /// own `model_id` argument, which is a claim rather than a credential.
    ///
    /// A listenable schema written through a route that carries no typed
    /// payload is REFUSED here, before any write: the export snapshot IS
    /// the payload's serde JSON, and a receipt-only admission has none.
    ///
    /// The deployment's [`PublicationLimits`] ride along in the returned
    /// plan. They are read from THIS engine's [`PublicationConfig`] and
    /// travel with the draft all the way to the seal, so the ceiling a
    /// host configured is necessarily the ceiling capture enforces.
    ///
    /// [`PublicationLimits`]: crate::publication::PublicationLimits
    /// [`PublicationConfig`]: crate::publication::PublicationConfig
    fn resolve_publication<A>(
        &self,
        authority: &A,
        fact_info: &SchemaInfo,
        owner: OwnerId,
        sidecars: &[SidecarPayload],
    ) -> Result<Option<crate::publication::PublicationPlan>, ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        if !fact_info.listenable {
            return Ok(None);
        }
        let schema_id = fact_info.schema_id.clone();
        let source = self
            .publication
            .source
            .clone()
            .expect("engine composition binds a source for every listenable schema");
        // Capture requires exactly one typed Fact payload of this schema and version.
        let mut matches = sidecars.iter().filter(|payload| {
            payload.kind == PayloadKind::Fact
                && payload.schema_id == schema_id
                && payload.schema_version == fact_info.schema_version
        });
        let Some(payload) = matches.next() else {
            return Err(super::errors::map_publication_error(
                &crate::publication::PublicationError::UntypedListenableWrite {
                    schema_id: schema_id.as_str().to_owned(),
                },
            ));
        };
        if matches.next().is_some() {
            return Err(super::errors::map_publication_error(
                &crate::publication::PublicationError::ExportFailed(format!(
                    "listenable schema {} was supplied twice in one admission",
                    schema_id.as_str()
                )),
            ));
        }
        let data = payload.to_protocol_json().map_err(|err| {
            super::errors::map_publication_error(
                &crate::publication::PublicationError::ExportFailed(err),
            )
        })?;
        let operation = self.operation_authority(authority)?;
        let authz = operation.authz();
        let model_id = authz.trusted_model_id().map(ToOwned::to_owned);
        // Host-bound attributes ride the SAME authorization context as the
        // trusted model id: nothing the payload carries can reach them.
        // `Proxiima.Publication.stampedProvenance`.
        let extensions = authz.publication_extensions().clone();
        Ok(Some(crate::publication::PublicationPlan::new(
            crate::publication::PublicationDraft::new(
                schema_id,
                fact_info.schema_version,
                source,
                owner,
                model_id,
                extensions,
                data,
            ),
            self.publication.limits,
        )))
    }

    /// Whether the Fact schema declares a natural key, by which storage may
    /// pick an existing series from the payload (`bind_fact_natural_key`).
    /// An unknown schema answers `false`; its write is refused as unknown.
    pub(in crate::engine) fn declares_natural_key(
        &self,
        schema_id: &crate::SchemaId,
        schema_version: SchemaVersion,
    ) -> bool {
        self.registry
            .natural_key_declaration(PayloadKind::Fact, schema_id, schema_version)
            .is_some_and(|declaration| !declaration.is_empty())
    }

    fn fact_schema_info(
        &self,
        schema_id: &crate::SchemaId,
        schema_version: SchemaVersion,
    ) -> Result<&SchemaInfo, ProtocolError> {
        if schema_id.as_str() == <crate::GoalChangeV1 as crate::FactPayload>::SCHEMA_ID {
            return Err(ProtocolError::invalid_argument(
                "schema_id",
                "core/goal-change-v1 is written only by a goal write (core_goal)",
            ));
        }
        self.registry
            .lookup_payload(schema_id, schema_version, PayloadKind::Fact)
            .ok_or_else(|| {
                ProtocolError::unknown_schema(schema_id.as_str(), schema_version.into_inner())
            })
    }

    pub(super) fn ingest_protocol_payload<'a>(
        &'a self,
        schema_id: &crate::SchemaId,
        schema_version: SchemaVersion,
        kind: PayloadKind,
        payload_bytes: &[u8],
        field: &str,
    ) -> Result<(&'a SchemaInfo, ProtocolPayload), ProtocolError> {
        let info = self
            .registry
            .lookup_payload(schema_id, schema_version, kind)
            .ok_or_else(|| {
                ProtocolError::unknown_schema(schema_id.as_str(), schema_version.into_inner())
            })?;
        let payload: serde_json::Value = serde_json::from_slice(payload_bytes).map_err(|e| {
            ProtocolError::invalid_argument(field, format!("invalid JSON payload: {e}"))
        })?;
        let payload = self
            .registry
            .ingest_protocol_payload(schema_id, schema_version, kind, &payload)
            .map_err(|e| ProtocolError::invalid_argument(field, e))?;
        Ok((info, payload))
    }
}

#[cfg(test)]
#[path = "ingest_tests.rs"]
mod tests;
