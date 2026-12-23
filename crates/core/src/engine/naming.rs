//! What a write names beside the entries it creates
//! (`Proxiima.Authentication.SystemPower`'s `cite`). Each write request
//! answers it by naming every one of its fields, so a field added later does
//! not compile until someone decides what it names. The engine's System seam
//! refuses a context sealer's write that names committed state before storage
//! is asked.

use crate::MemoryId;
use crate::verbs::fact_ingest::FactWriteCommand;
use crate::verbs::goal_write::GoalCreateRequest;

use super::goal_write::{GoalCreatePayloadWriteRequest, GoalModifyRequest, GoalTransitionRequest};
use super::memory_authoring::{DerivedMemory, MemoryTarget};

/// Whether a write names committed state. Every write gate takes one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::engine) enum Naming {
    /// The write creates its entries and names nothing committed. Its replay
    /// keys are judged in its writer's own key space
    /// ([`crate::verbs::idempotency::KeySpace`]).
    NewEntries,
    /// The write names committed state: an entry, a series, a natural key, a
    /// cited object or blob, or the owner's sidecar rows, cursors and host
    /// state.
    Committed,
}

impl Naming {
    pub(in crate::engine) const fn of(names_committed: bool) -> Self {
        if names_committed {
            Self::Committed
        } else {
            Self::NewEntries
        }
    }
}

/// A Fact draft. `natural_key` when its schema declares one, by which
/// storage may pick an existing series from the payload.
pub(in crate::engine) fn fact_draft(draft: &FactWriteCommand, natural_key: bool) -> Naming {
    let FactWriteCommand {
        schema_id: _,
        schema_version: _,
        handle,
        source_id: _,
        // Replay keys, judged in the writer's key space.
        ingest_key: _,
        payload: _,
        rendered_text: _,
        lexical_language: _,
        receipt: _,
        occurred_at: _,
        citation,
        additional_references,
        refs,
        blob_id,
        kind: _,
        request: _,
    } = draft;
    Naming::of(
        natural_key
            || handle.is_some()
            || citation.is_some()
            || !additional_references.is_empty()
            || !refs.is_empty()
            || blob_id.is_some(),
    )
}

/// A derived memory. Its target names a series: a revision's prior, or a
/// handle the caller picked that storage may already hold.
pub(in crate::engine) fn derived(memory: &DerivedMemory) -> Naming {
    let DerivedMemory {
        target,
        destination: _,
        text: _,
        sidecar_payload: _,
        origins: _,
        identity: _,
        extra_refs: _,
        guided_by: _,
        lexical_language: _,
        external_origins: _,
        external_references: _,
        request: _,
    } = memory;
    match target {
        MemoryTarget::Series(_) | MemoryTarget::Revision(_) | MemoryTarget::HeadRevision(_) => {
            Naming::Committed
        }
    }
}

/// A Goal create from a dynamic payload. The Goal is new; its `request_id`
/// is judged in the writer's key space. What it names besides, save what
/// the same unit wrote (`written`), is committed state.
pub(in crate::engine) fn goal_create_payload(
    request: &GoalCreatePayloadWriteRequest,
    written: &[MemoryId],
) -> Naming {
    let GoalCreatePayloadWriteRequest {
        owner: _,
        topology,
        payload: _,
        request_id: _,
        authorship: _,
        author_self_perspective_id,
    } = request;
    Naming::of(
        topology.names_committed(written)
            || author_self_perspective_id.is_some_and(|memory| !written.contains(&memory)),
    )
}

/// A typed Goal create, as [`goal_create_payload`].
pub(in crate::engine) fn goal_create<P>(
    request: &GoalCreateRequest<P>,
    written: &[MemoryId],
) -> Naming {
    let GoalCreateRequest {
        owner: _,
        topology,
        title: _,
        text: _,
        payload: _,
        request_id: _,
        authorship: _,
        author_self_perspective_id,
    } = request;
    Naming::of(
        topology.names_committed(written)
            || author_self_perspective_id.is_some_and(|memory| !written.contains(&memory)),
    )
}

/// A Goal transition edits the committed Goal its prior names.
pub(in crate::engine) fn goal_transition(request: &GoalTransitionRequest) -> Naming {
    let GoalTransitionRequest {
        owner: _,
        prior_goal_id: _,
        transition: _,
        authorship: _,
        request_id: _,
        author_self_perspective_id: _,
    } = request;
    Naming::Committed
}

/// A Goal modify edits the committed Goal its prior names.
pub(in crate::engine) fn goal_modify(request: &GoalModifyRequest) -> Naming {
    let GoalModifyRequest {
        owner: _,
        prior_goal_id: _,
        replacement: _,
        authorship: _,
        request_id: _,
        evidence: _,
        motivated_by: _,
        prerequisites: _,
        author_self_perspective_id: _,
    } = request;
    Naming::Committed
}

#[cfg(test)]
#[path = "naming_tests.rs"]
mod tests;
