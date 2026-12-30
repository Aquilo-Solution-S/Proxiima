use super::super::memory_spaces::ResolvedMemorySpace;
use super::{AUTHORING_BODY_MAX, AUTHORING_TITLE_MAX};
use crate::catalog::validate_trimmed_len;
use crate::catalog::{Replay, ToolEffect};
use crate::protocol::tool as protocol_tool;
use crate::verbs::fact_ingest::{FactWriteCommand, InlineCitedObjectDraft};
use crate::{MemoryId, MemoryKind, RevisedVersion, Tool, ToolCtx, ToolError};
use crate::{SchemaId, SchemaVersion, canonical_json_bytes};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{AgentNoteV1, FactPayload, SidecarPayload};

use super::util::{
    fingerprint_revised_version, normalize_tags, parse_idempotency_key, parse_revised_version,
};

pub(crate) const SOURCE_ID: &str = crate::ledger!(Proxiima.Admission.rememberedNoteSource);
pub(crate) const NOTE_NAMESPACE: uuid::Uuid = uuid::Uuid::from_bytes([
    0x91, 0x3e, 0xa1, 0x4c, 0x12, 0x9b, 0x4f, 0xa1, 0x86, 0x2c, 0xb7, 0x2e, 0x18, 0x5d, 0xc7, 0x77,
]);

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RememberArgs {
    #[schemars(
        length(min = 1, max = AUTHORING_TITLE_MAX),
        description = "Short title, trimmed before measuring."
    )]
    pub title: String,
    #[schemars(
        length(min = 1, max = AUTHORING_BODY_MAX),
        description = "Fact text, trimmed before measuring."
    )]
    pub body: String,
    #[serde(default)]
    #[schemars(
        length(max = super::util::MAX_TAGS),
        inner(length(min = 1, max = super::util::MAX_TAG_CHARS)),
        description = "Search tags are stored and matched in lowercase."
    )]
    pub tags: Vec<String>,
    #[schemars(
        length(min = 1, max = crate::IdempotencyKey::MAX_CHARS),
        description = "Reuse to replay. Changed content returns `idempotency_conflict`."
    )]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Revise this live note with a new idempotency_key. The new version replaces it in default search."
    )]
    pub supersedes: Option<String>,
    #[serde(default)]
    #[schemars(description = super::IF_HEAD_DOC)]
    pub if_head: bool,
    #[serde(default)]
    #[schemars(
        description = "Cite an artifact by cited_object_id or supply all three object_* fields inline."
    )]
    pub citation: Option<RememberCitation>,
    #[serde(default)]
    #[schemars(description = super::SPACE_DOC)]
    pub space: Option<String>,
    #[serde(default)]
    #[schemars(description = super::OBSERVED_AT_DOC)]
    pub observed_at: Option<String>,
    #[serde(default)]
    #[schemars(description = super::LANGUAGE_DOC)]
    pub language: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RememberCitation {
    #[serde(default)]
    #[schemars(
        description = "Existing object UUID from this owner, e.g. from a completed upload."
    )]
    pub cited_object_id: Option<String>,
    #[serde(default)]
    #[schemars(description = "Registered CitedObject schema from proxiima://schemas{?kind}.")]
    pub object_schema_id: Option<String>,
    #[serde(default)]
    #[schemars(description = "Inline schema version.")]
    pub object_schema_version: Option<u32>,
    #[serde(default)]
    #[schemars(
        schema_with = "any_json_value",
        description = "Inline JSON matching the schema."
    )]
    pub object_payload: Option<serde_json::Value>,
}

/// The schema of a payload any JSON value may fill: every JSON type, so a
/// client that validates property types accepts what the field accepts.
fn any_json_value(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type": ["array", "boolean", "null", "number", "object", "string"]
    })
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct RememberOutput {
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
}

#[derive(Debug)]
pub struct RememberTool;

impl RememberTool {
    /// Follows the description where `core_decide` is offered too.
    pub const BESIDE_DECIDE: &'static str =
        "For a decision, or a new rule or change of the person's own, use core_decide.";
}

impl Tool for RememberTool {
    const OPEN_WORLD: bool = false;
    const NAME: &'static str = protocol_tool::CORE_REMEMBER;
    const TITLE: &'static str = "Remember a fact";
    const DESCRIPTION: &'static str =
        "Save an observation as a Fact. For a raw conversation turn use core_record_utterance.";
    const EFFECT: Option<ToolEffect> = Some(ToolEffect::Additive(Replay::NonIdempotent));
    type Args = RememberArgs;
    type Output = RememberOutput;

    fn call(
        ctx: ToolCtx,
        args: RememberArgs,
    ) -> futures::future::BoxFuture<'static, Result<RememberOutput, ToolError>> {
        Box::pin(async move {
            let note = parse_note_write(
                &ctx,
                NoteWriteInput {
                    title: &args.title,
                    body: &args.body,
                    tags: args.tags,
                    idempotency_key: parse_idempotency_key(args.idempotency_key.as_deref())?,
                    supersedes: parse_revised_version(args.supersedes.as_deref(), args.if_head)?,
                    citation: args.citation,
                    space: args.space.as_deref(),
                    observed_at: args.observed_at.as_deref(),
                    language: args.language.as_deref(),
                },
            )?;
            let authz = note.authz.clone();
            let owner = note.space.owner;
            let request = note.request.clone();
            let written = async {
                let prepared = prepare_note_write(&ctx, note).await?;
                execute_note_write(&ctx, prepared).await
            }
            .await;
            match written {
                Ok(outcome) => Ok(RememberOutput {
                    handle: outcome.memory_id.into_inner().to_string(),
                    idempotent_replay: outcome.idempotent_replay,
                    forgotten: outcome.forgotten,
                    superseded: outcome.displaced.map(|head| head.into_inner().to_string()),
                }),
                Err(refusal) => {
                    let replay = ctx
                        .engine()
                        .replay_or(&authz, &owner, MemoryKind::Fact, request.as_ref(), refusal)
                        .await?;
                    Ok(RememberOutput {
                        handle: replay.memory_id.into_inner().to_string(),
                        idempotent_replay: true,
                        forgotten: replay.forgotten,
                        superseded: None,
                    })
                }
            }
        })
    }
}

/// Inputs shared by `core_remember` and episode remember items.
pub(crate) struct NoteWriteInput<'a> {
    pub title: &'a str,
    pub body: &'a str,
    pub tags: Vec<String>,
    pub idempotency_key: Option<crate::IdempotencyKey>,
    pub supersedes: Option<RevisedVersion>,
    pub citation: Option<RememberCitation>,
    pub space: Option<&'a str>,
    pub observed_at: Option<&'a str>,
    pub language: Option<&'a str>,
}

pub(crate) struct PreparedNoteWrite {
    pub authz: crate::AuthzContext,
    pub draft: FactWriteCommand,
    /// The version that must still be the head of the draft's series.
    pub required_head: Option<MemoryId>,
    pub payload: AgentNoteV1,
    pub citation: Option<RememberCitation>,
}

/// One agent-note write as its arguments alone say it.
pub(crate) struct ParsedNote<'a> {
    pub space: ResolvedMemorySpace,
    pub authz: crate::AuthzContext,
    title: &'a str,
    body: &'a str,
    tags: Vec<String>,
    /// What the request ledger judges; `None` without an `idempotency_key`.
    pub request: Option<crate::RequestKey>,
    supersedes: Option<RevisedVersion>,
    citation: Option<RememberCitation>,
    observed_at: Option<&'a str>,
    language: Option<&'a str>,
}

/// Validate one agent-note write for remember or episode. It reads no memory,
/// so the request key is known whatever has happened to the ones it names.
pub(crate) fn parse_note_write<'a>(
    ctx: &ToolCtx,
    input: NoteWriteInput<'a>,
) -> Result<ParsedNote<'a>, ToolError> {
    let title = validate_trimmed_len("title", input.title, AUTHORING_TITLE_MAX)?;
    let body = validate_trimmed_len("body", input.body, AUTHORING_BODY_MAX)?;
    let (space, authz) = super::super::memory_spaces::resolve_space_for_write(ctx, input.space)?;
    let tags = normalize_tags(input.tags)?;

    let request = input
        .idempotency_key
        .map(|key| {
            let mut fp = crate::ContentFingerprint::builder(crate::KeyScope::Note)
                .text("title", title)
                .text("body", body)
                .tags(tags.iter().map(String::as_str));
            fp = match &input.citation {
                None => fp.absent_bytes("citation"),
                Some(citation) => fingerprint_citation(fp, citation)?,
            };
            fp = fingerprint_revised_version(fp, input.supersedes);
            Ok::<_, ToolError>(crate::RequestKey::new(
                crate::KeyScope::Note,
                key,
                fp.build(),
            ))
        })
        .transpose()?;

    Ok(ParsedNote {
        space,
        authz,
        title,
        body,
        tags,
        request,
        supersedes: input.supersedes,
        citation: input.citation,
        observed_at: input.observed_at,
        language: input.language,
    })
}

/// Assemble the write of a parsed note, reading the version it revises.
pub(crate) async fn prepare_note_write(
    ctx: &ToolCtx,
    note: ParsedNote<'_>,
) -> Result<PreparedNoteWrite, ToolError> {
    let ParsedNote {
        space,
        authz,
        title,
        body,
        tags,
        request,
        supersedes,
        citation,
        observed_at,
        language,
    } = note;
    let idempotency_key = request
        .as_ref()
        .map(|request| request.key().as_str().to_owned());
    let (note_id, series_handle) = resolve_note_identity(
        ctx,
        &authz,
        space.owner,
        idempotency_key.as_deref(),
        supersedes.map(RevisedVersion::memory_id),
    )
    .await?;

    let payload = AgentNoteV1 {
        note_id,
        title: title.to_string(),
        body: body.to_string(),
        tags,
        idempotency_key,
    };
    let occurred_at = super::util::parse_happened_at(observed_at, time::OffsetDateTime::now_utc())?;
    let lexical_language =
        crate::lexical_language::resolve_lexical_language(language, &format!("{title}\n{body}"))
            .map_err(|err| ToolError::InvalidInput(err.to_string()))?;

    let mut draft = FactWriteCommand {
        occurred_at,
        ..FactWriteCommand::from_payload(SOURCE_ID, &payload)
    }
    .with_lexical_language(Some(lexical_language));
    if let Some(series) = series_handle {
        draft = draft.with_handle(Some(series));
    }

    if let Some(request) = request {
        draft = draft.request_key(request);
    } else if supersedes.is_some() {
        return Err(ToolError::InvalidInput(
            "supersedes requires a new idempotency_key".into(),
        ));
    }

    Ok(PreparedNoteWrite {
        authz,
        draft,
        required_head: supersedes.and_then(RevisedVersion::required_head),
        payload,
        citation,
    })
}

async fn resolve_note_identity(
    ctx: &ToolCtx,
    authz: &crate::AuthzContext,
    write_owner: crate::OwnerId,
    idempotency_key: Option<&str>,
    supersedes: Option<MemoryId>,
) -> Result<(uuid::Uuid, Option<uuid::Uuid>), ToolError> {
    let Some(prior_id) = supersedes else {
        let note_id = idempotency_key.map_or_else(uuid::Uuid::now_v7, |key| {
            uuid::Uuid::new_v5(&NOTE_NAMESPACE, key.as_bytes())
        });
        return Ok((note_id, None));
    };
    let engine = ctx.engine();
    let response = engine
        .get_memory(
            authz,
            &crate::GetMemoryReadRequest {
                memory_id: prior_id,
                neighbor_edges: crate::NeighborEdges::None,
                at: crate::storage_ports::other_stores::ReadAt::Version,
            },
        )
        .await?;
    let snapshot = response.memory.ok_or_else(|| {
        ToolError::InvalidInput(format!(
            "supersedes must name a live core/agent-note-v1 Fact; {} was not found",
            prior_id.into_inner()
        ))
    })?;
    if snapshot.kind != crate::EntityKind::Fact
        || snapshot.schema_id.as_str() != AgentNoteV1::SCHEMA_ID
    {
        return Err(super::util::cannot_replace(
            ctx,
            &snapshot,
            AgentNoteV1::SCHEMA_ID,
        ));
    }
    if snapshot.owner != write_owner {
        return Err(ToolError::InvalidInput(
            "supersedes must name a Fact in the same memory space".into(),
        ));
    }
    let payload_json = super::super::get_memory::snapshot_payload_value(snapshot.payload.as_ref())?;
    let note: AgentNoteV1 = serde_json::from_value(payload_json).map_err(|err| {
        ToolError::InvalidInput(format!("supersedes target is not an agent note: {err}"))
    })?;
    let schema_id = AgentNoteV1::schema_id();
    let series = engine
        .owned_series_handle(
            authz,
            write_owner,
            &schema_id,
            AgentNoteV1::sidecar_table().expect("agent note has a sidecar"),
            &[(
                "note_id",
                crate::verbs::query::SidecarAtom::Uuid(note.note_id),
            )],
        )
        .await?
        .ok_or_else(|| {
            ToolError::InvalidInput("supersedes must name a live core/agent-note-v1 Fact".into())
        })?;
    Ok((note.note_id, Some(series)))
}

fn fingerprint_citation(
    fp: crate::verbs::idempotency::ContentFingerprintBuilder,
    citation: &RememberCitation,
) -> Result<crate::verbs::idempotency::ContentFingerprintBuilder, ToolError> {
    if let Some(ref id) = citation.cited_object_id {
        let uuid = super::super::facts_citing_object::parse_cited_object_id(id)?;
        return Ok(fp.bytes("citation", uuid.as_bytes()));
    }
    let schema_id = citation.object_schema_id.as_deref().unwrap_or("");
    let version = citation.object_schema_version.unwrap_or(0);
    let payload = citation
        .object_payload
        .clone()
        .unwrap_or(serde_json::Value::Null);
    Ok(fp.schema_payload("citation", schema_id, version, &payload))
}

pub(crate) async fn execute_note_write(
    ctx: &ToolCtx,
    prepared: PreparedNoteWrite,
) -> Result<crate::FactIngestOutcome, ToolError> {
    let engine = ctx.engine();
    let PreparedNoteWrite {
        authz,
        draft,
        required_head,
        payload,
        citation,
    } = prepared;
    let sidecars = [SidecarPayload::fact(payload)];
    let authorized = match citation.map(remember_citation_drafts).transpose()? {
        None => {
            engine
                .authorize_fact_ingest(&authz, draft, &sidecars)
                .await?
        }
        Some(RememberCitationDrafts::Inline { cited_object }) => {
            engine
                .authorize_fact_with_citation(&authz, draft, cited_object, &sidecars)
                .await?
        }
        Some(RememberCitationDrafts::ByRef { cited_object_id }) => {
            engine
                .authorize_fact_with_citation_by_ref(&authz, draft, cited_object_id, &sidecars)
                .await?
        }
    }
    .requiring_head(required_head);
    Ok(engine.ingest_authorized_fact(&authorized).await?)
}

/// Validated citation input: inline artifact payload, or a reference to
/// an already-stored cited object.
#[derive(Debug)]
enum RememberCitationDrafts {
    Inline {
        cited_object: InlineCitedObjectDraft,
    },
    ByRef {
        cited_object_id: uuid::Uuid,
    },
}

// `Proxiima.Citations.citationInput`.
fn remember_citation_drafts(
    citation: RememberCitation,
) -> Result<RememberCitationDrafts, ToolError> {
    let has_inline_field = citation.object_schema_id.is_some()
        || citation.object_schema_version.is_some()
        || citation.object_payload.is_some();
    match (citation.cited_object_id, has_inline_field) {
        (Some(reference), false) => {
            let cited_object_id =
                super::super::facts_citing_object::parse_cited_object_id(&reference)?;
            Ok(RememberCitationDrafts::ByRef { cited_object_id })
        }
        (None, true) => {
            let (Some(schema_id), Some(schema_version), Some(payload)) = (
                citation.object_schema_id,
                citation.object_schema_version,
                citation.object_payload,
            ) else {
                return Err(ToolError::InvalidInput(
                    "an inline citation requires object_schema_id, object_schema_version, \
                     and object_payload together"
                        .into(),
                ));
            };
            Ok(RememberCitationDrafts::Inline {
                cited_object: InlineCitedObjectDraft {
                    schema_id: SchemaId::new(schema_id),
                    schema_version: SchemaVersion::new(schema_version),
                    payload_bytes: encode_json_payload(&payload),
                },
            })
        }
        (Some(_), true) => Err(ToolError::InvalidInput(
            "citation accepts either cited_object_id or the inline object_* fields, not both"
                .into(),
        )),
        (None, false) => Err(ToolError::InvalidInput(
            "citation requires cited_object_id or the inline object_* fields \
             (object_schema_id, object_schema_version, object_payload)"
                .into(),
        )),
    }
}

fn encode_json_payload(value: &serde_json::Value) -> Vec<u8> {
    canonical_json_bytes(value)
}

#[cfg(test)]
mod citation_tests {
    use super::*;

    #[test]
    fn citation_input_matches_ledger_vectors() {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../../../tests/ledger_vectors.json")).unwrap();
        let rows = vectors["Proxiima.Citations.citationInput"]
            .as_array()
            .unwrap();
        for row in rows {
            let has_reference = row["in"][0].as_bool().unwrap();
            let inline = row["in"][1].as_str().unwrap();
            let draft = RememberCitation {
                cited_object_id: has_reference.then(|| uuid::Uuid::nil().to_string()),
                object_schema_id: (inline != "absent").then(|| "core/test".into()),
                object_schema_version: (inline == "complete").then_some(1),
                object_payload: (inline == "complete").then(|| serde_json::json!({})),
            };
            let actual = remember_citation_drafts(draft)
                .ok()
                .map(|draft| match draft {
                    RememberCitationDrafts::Inline { .. } => "inlineObject",
                    RememberCitationDrafts::ByRef { .. } => "reference",
                });
            assert_eq!(actual, row["out"].as_str(), "{row}");
        }
    }
}
