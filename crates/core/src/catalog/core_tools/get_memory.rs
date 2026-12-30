//! `core/get_memory` — wire-facing single-memory read by UUID.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::engine::GetMemoryReadRequest;
use crate::read_models::{DerivedMemoryKind, RetractedGroundsCounts, RetractedGroundsSummary};
use crate::{MemoryKind, NeighborEdges};
use crate::{ToolCtx, ToolError};

use super::memory::search::{NeighborEdge, neighbor_edges_from_rows};
use super::turn::Turn;
use super::written_by::{Asker, WrittenBy};

/// Which version of the memory's series a read answers with.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum VersionSelector {
    /// The version `memory` names.
    #[default]
    Exact,
    /// The newest version of the series `memory` belongs to that the caller
    /// may read.
    Head,
}

impl VersionSelector {
    pub(crate) fn read_at(self) -> crate::storage_ports::other_stores::ReadAt {
        match self {
            Self::Exact => crate::storage_ports::other_stores::ReadAt::Version,
            Self::Head => crate::storage_ports::other_stores::ReadAt::SeriesHead,
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GetMemoryArgs {
    /// Memory reference: Memory UUID.
    pub memory: String,
    /// One-hop edges touching the memory: `none` (default), `structural`
    /// (`origin` and `reference` pins), or `all` (structural pins first, then
    /// session `read` pins).
    #[serde(default)]
    pub neighbor_edges: NeighborEdges,
    /// Optional space key from `core_memory_spaces`. Local and remote reads
    /// reject a supplied key that is unknown or unreadable. The output
    /// reports the memory's own space.
    #[serde(default)]
    pub space: Option<String>,
    /// `exact` (default) reads the named version; `head` reads the newest
    /// readable version of its series, in this store or the one that issued
    /// the UUID. The output's `memory` names the version returned.
    #[serde(default)]
    pub version: VersionSelector,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct GetMemoryOutput {
    /// The version this read returned.
    pub memory: String,
    /// On a batch head read, the requested version whose series this row answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_memory: Option<String>,
    /// Read this exact version when the caller can use the memory resource.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
    /// The series every version of this memory shares.
    pub series: String,
    pub space: String,
    /// The authoritative owner UUID, independent of the selected space key
    /// and the principal that wrote this memory.
    pub owner: uuid::Uuid,
    /// Present where somebody else wrote it, so that its "I" and "my" are not
    /// the caller's. Absent on the caller's own words and in their own space.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub written_by: Option<WrittenBy>,
    pub by: uuid::Uuid,
    pub via: Option<uuid::Uuid>,
    pub kind: crate::EntityKind,
    pub schema_id: String,
    pub schema_version: u32,
    /// When this version was written, in the RFC 3339 form
    /// `core_search_memories` gives `created_at`. Present on every memory,
    /// including another store's.
    #[serde(with = "time::serde::rfc3339")]
    #[schemars(with = "String")]
    pub created_at: time::OffsetDateTime,
    /// When the observation occurred (a backdated import's `observed_at`,
    /// else the write time), in the RFC 3339 form `core_search_memories`
    /// gives `created_at`. Present on every Fact, including another store's.
    #[serde(
        default,
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Option<String>")]
    pub occurred_at: Option<time::OffsetDateTime>,
    pub payload: serde_json::Value,
    pub title: Option<String>,
    pub body: Option<String>,
    pub tags: Vec<String>,
    /// Who said a conversation turn, where, with which tool and when. Absent
    /// when the memory is no turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<Turn>,
    /// On a decision of this store: the resource that reads the sentences it
    /// rests on and the version it replaced. Absent on every other memory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    pub guided_by: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub neighbor_edges: Option<Vec<NeighborEdge>>,
    /// Whether the local neighbor sample omitted edges in the requested scope.
    /// Absent for remote reads or when neighbor edges were not requested.
    /// Follow the paged lineage resource to recover omitted ancestry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub neighbor_edges_truncated: Option<bool>,
    /// Present only on a local derived Memory (`Abstraction` or `Perspective`)
    /// when at least one readable direct ground is forgotten or witnessed as
    /// hard-erased. Absent when zero or for Facts and remote memories.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retracted_grounds: Option<RetractedGroundsCounts>,
}

/// # Errors
///
/// Returns invalid-reference, storage, or projection failures.
pub async fn get_memory(ctx: ToolCtx, args: GetMemoryArgs) -> Result<GetMemoryOutput, ToolError> {
    let memory_id = ctx.resolve_memory(&args.memory)?;
    let engine = ctx.engine();
    let is_local = crate::memory_store_number(memory_id.into_inner()) == engine.store_number();
    // `Proxiima.Query.validateReadSpace`.
    if args.space.is_some() || is_local {
        super::memory_spaces::resolve_space_owner(
            &ctx,
            args.space.as_deref(),
            super::memory_spaces::SpaceDefault::Current,
        )?;
    }
    if !is_local {
        return remote_memory_output(
            &ctx,
            memory_id.into_inner(),
            args.version,
            args.neighbor_edges,
        )
        .await;
    }
    let reader = engine.row_reader(ctx.authz()).await?;
    let read = reader
        .get_memory(&GetMemoryReadRequest {
            memory_id,
            neighbor_edges: args.neighbor_edges,
            at: args.version.read_at(),
        })
        .await
        .map_err(ToolError::from);
    let mut response = match read {
        Ok(response) => response,
        // The engine's not-found names no handle.
        Err(err) if err.kind() == crate::catalog::ToolErrorKind::NotFound => {
            return Err(absent_memory(&ctx, &reader, memory_id, &args.memory).await);
        }
        Err(err) => return Err(err),
    };
    let Some(snapshot) = response.memory.take() else {
        return Err(absent_memory(&ctx, &reader, memory_id, &args.memory).await);
    };
    let neighbor_edges = response
        .neighbor_edges_truncated
        .map(|_| neighbor_edges_from_rows(&ctx, response.neighbor_edges));
    let retracted_grounds = if DerivedMemoryKind::of(snapshot.kind).is_some() {
        reader
            .retracted_grounds_for(&[snapshot.memory_id])
            .await?
            .get(&snapshot.memory_id)
            .and_then(RetractedGroundsSummary::counts)
    } else {
        None
    };
    let mut output = project_memory_snapshot(&ctx, snapshot, neighbor_edges, retracted_grounds)?;
    output.neighbor_edges_truncated = response.neighbor_edges_truncated;
    Ok(output)
}

/// The Goals among `ids` that the caller may read through the Goal resource.
pub(super) async fn goals_to_read(
    ctx: &ToolCtx,
    reader: &crate::row_reader::RowReader<'_>,
    ids: &[crate::MemoryId],
) -> Vec<uuid::Uuid> {
    const GOAL: &crate::spiice::ResourceContract =
        crate::spiice::spiice0::resource(crate::protocol::resource::GOAL);
    if !ctx.may_read_resource(GOAL) {
        return Vec::new();
    }
    reader.goals_among(ids).await
}

/// The exact version's address, when the caller can use the memory resource.
pub(super) fn memory_uri(ctx: &ToolCtx, memory: uuid::Uuid) -> Option<String> {
    const MEMORY: &crate::spiice::ResourceContract =
        crate::spiice::spiice0::resource(crate::protocol::resource::MEMORY);
    ctx.may_read_resource(MEMORY)
        .then(|| format!("proxiima://{}/{memory}", MEMORY.path))
}

/// The resource that reads the Goal `goal`.
pub(super) fn goal_uri(goal: uuid::Uuid) -> String {
    format!("proxiima://goal/{goal}")
}

/// The resource that reads every version of the Goal series `handle`: `None`
/// where the caller's token does not offer it.
pub(super) fn goal_versions_uri(ctx: &ToolCtx, handle: uuid::Uuid) -> Option<String> {
    const VERSIONS: &crate::spiice::ResourceContract =
        crate::spiice::spiice0::resource(crate::protocol::resource::GOAL_VERSIONS);
    ctx.may_read_resource(VERSIONS)
        .then(|| format!("{}/versions", goal_uri(handle)))
}

/// Why no memory answers `raw`: a Goal the caller reads is named with the
/// resource that serves it, and anything else is not found.
async fn absent_memory(
    ctx: &ToolCtx,
    reader: &crate::row_reader::RowReader<'_>,
    memory_id: crate::MemoryId,
    raw: &str,
) -> ToolError {
    match goals_to_read(ctx, reader, &[memory_id]).await.first() {
        None => ToolError::memory_not_found(raw),
        Some(goal) => ToolError::NotFound(format!(
            "{raw} is a Goal, not a memory: read {}",
            goal_uri(*goal)
        )),
    }
}

/// A remote UUID read through the other-stores port, as the caller.
/// The port supplies the memory's owner, payload and occurrence time, and
/// when `neighbor_edges` is enabled, the returned version's one-hop edges.
pub(super) async fn remote_memory_output(
    ctx: &ToolCtx,
    origin: uuid::Uuid,
    version: VersionSelector,
    neighbor_edges: NeighborEdges,
) -> Result<GetMemoryOutput, ToolError> {
    let memory = match version {
        VersionSelector::Exact => super::other_stores::read_origin(ctx, origin).await?.1,
        VersionSelector::Head => super::other_stores::read_head(ctx, origin).await?,
    };
    let neighbor_edges = if let Some(scope) = neighbor_edges.scope() {
        let edges = super::other_stores::read_neighbor_edges(ctx, memory.handle, scope).await?;
        Some(
            edges
                .into_iter()
                .map(|edge| NeighborEdge {
                    source: edge.source.to_string(),
                    target: super::wire_ref::format_remote_target(edge.target),
                    kind: edge.kind,
                })
                .collect(),
        )
    } else {
        None
    };
    Ok(GetMemoryOutput {
        neighbor_edges,
        ..project_remote_memory(ctx, memory)
    })
}

/// Project a UUID-checked remote row for either a single or a batch read.
pub(super) fn project_remote_memory(
    ctx: &ToolCtx,
    memory: crate::storage_ports::other_stores::RemoteMemory,
) -> GetMemoryOutput {
    let turn = Turn::of_remote(&memory);
    GetMemoryOutput {
        memory: memory.handle.to_string(),
        requested_memory: None,
        uri: memory_uri(ctx, memory.handle),
        series: memory.series.to_string(),
        // `Proxiima.Query.spaceLabel`.
        space: memory.owner.to_string(),
        owner: memory.owner.into_inner(),
        written_by: Asker::of(ctx).written_by(memory.kind, memory.owner, memory.writer.by),
        by: memory.writer.by,
        via: memory.writer.via,
        kind: memory.kind,
        schema_id: memory.schema_id,
        schema_version: memory.schema_version.into_inner(),
        created_at: memory.created_at,
        occurred_at: memory.occurred_at,
        payload: memory.payload,
        title: memory.title,
        body: Some(memory.body),
        tags: memory.tags,
        turn,
        why: None,
        guided_by: Vec::new(),
        neighbor_edges: None,
        neighbor_edges_truncated: None,
        retracted_grounds: None,
    }
}

/// Project a storage snapshot into the wire output shape shared by
/// `get_memory`, the `proxiima://memories` batch read, and
/// `facts_citing_object`.
///
/// `Proxiima.Query.spaceLabel`.
/// The reported space comes from the stored owner, so follow-up writes target that owner regardless of the supplied space.
pub(super) fn project_memory_snapshot(
    ctx: &ToolCtx,
    snapshot: crate::read_models::MemorySnapshot,
    neighbor_edges: Option<Vec<NeighborEdge>>,
    retracted_grounds: Option<RetractedGroundsCounts>,
) -> Result<GetMemoryOutput, ToolError> {
    let space = super::memory_spaces::space_key_for_owner(ctx, snapshot.owner);
    let payload = snapshot_payload_value(snapshot.payload.as_ref())?;
    let display = snapshot
        .payload
        .as_ref()
        .map(crate::SidecarPayload::display)
        .unwrap_or_default();
    let title = display.title;
    let turn = display
        .turn
        .map(|words| Turn::of(&words, snapshot.occurred_at, snapshot.created_at));
    let why = super::memory_why::why_uri(
        ctx,
        snapshot.schema_id.as_str(),
        snapshot.memory_id.into_inner(),
    );
    Ok(GetMemoryOutput {
        memory: snapshot.memory_id.into_inner().to_string(),
        requested_memory: None,
        uri: memory_uri(ctx, snapshot.memory_id.into_inner()),
        series: snapshot.series.into_inner().to_string(),
        space,
        owner: snapshot.owner.into_inner(),
        written_by: Asker::of(ctx).written_by(snapshot.kind, snapshot.owner, snapshot.writer.by),
        by: snapshot.writer.by,
        via: snapshot.writer.via,
        kind: snapshot.kind,
        schema_id: snapshot.schema_id.as_str().to_string(),
        schema_version: snapshot.schema_version.into_inner(),
        created_at: snapshot.created_at,
        occurred_at: snapshot.occurred_at,
        payload,
        title,
        // Storage derived both through the schema's display rule, the one a
        // search hit reports through.
        body: snapshot.text,
        tags: snapshot.tags,
        turn,
        why,
        guided_by: snapshot
            .guided_by
            .into_iter()
            .map(|id| id.into_inner().to_string())
            .collect(),
        neighbor_edges,
        neighbor_edges_truncated: None,
        retracted_grounds,
    })
}

pub(super) fn snapshot_payload_value(
    payload: Option<&crate::SidecarPayload>,
) -> Result<serde_json::Value, ToolError> {
    let Some(payload) = payload else {
        return Ok(serde_json::Value::Null);
    };
    payload
        .to_protocol_json()
        .map_err(|err| ToolError::Other(format!("serialize typed payload: {err}")))
}

pub(super) fn memory_class(kind: crate::EntityKind) -> Result<MemoryKind, ToolError> {
    MemoryKind::of(kind)
        .ok_or_else(|| ToolError::Other(format!("unknown memory kind: {}", kind.as_str())))
}

#[cfg(test)]
mod tests {
    use super::{GetMemoryOutput, WrittenBy, project_memory_snapshot, project_remote_memory};
    use crate::catalog::core_tools::memory_spaces::test_ctx::ctx_for;
    use crate::read_models::MemorySnapshot;
    use crate::storage_ports::other_stores::RemoteMemory;
    use crate::{EntityKind, MemoryId, SchemaId, SchemaVersion, UserId, WriterAttribution};

    #[test]
    fn local_and_remote_memory_outputs_keep_the_recorded_writer() {
        let ctx = ctx_for(UserId::new(uuid::Uuid::from_u128(1)), Vec::new());
        let origin = crate::new_memory_uuid(1);
        for via in [None, Some(uuid::Uuid::from_u128(3))] {
            let writer = WriterAttribution {
                by: uuid::Uuid::from_u128(2),
                via,
            };
            let local = project_memory_snapshot(
                &ctx,
                MemorySnapshot {
                    memory_id: MemoryId::new(crate::new_memory_uuid(0)),
                    earlier: Vec::new(),
                    series: crate::SeriesHandle::new(crate::new_memory_uuid(0)),
                    kind: EntityKind::Fact,
                    schema_id: SchemaId::new("core/agent-note-v1".into()),
                    schema_version: SchemaVersion::new(1),
                    owner: ctx.owner(),
                    writer,
                    created_at: time::OffsetDateTime::UNIX_EPOCH,
                    occurred_at: Some(time::OffsetDateTime::UNIX_EPOCH),
                    text: Some("stored note".into()),
                    tags: Vec::new(),
                    payload: None,
                    guided_by: Vec::new(),
                },
                None,
                None,
            )
            .expect("local projection");
            let remote_memory = RemoteMemory {
                owner: crate::OwnerId::new(uuid::Uuid::from_u128(4)),
                writer,
                schema_id: "remote/note".into(),
                body: "stored remote note".into(),
                ..RemoteMemory::fixture(origin)
            };
            let remote = project_remote_memory(&ctx, remote_memory.clone());
            assert_eq!(local.owner, ctx.owner().into_inner());
            assert_eq!(local.space, "current");
            assert_eq!(remote.owner, remote_memory.owner.into_inner());
            assert_eq!(remote.space, remote_memory.owner.to_string());
            assert_eq!(remote.payload, remote_memory.payload);
            assert_eq!(remote.created_at, remote_memory.created_at);
            assert_eq!(remote.occurred_at, remote_memory.occurred_at);
            assert_eq!(local.written_by, None, "it is in the reader's own space");
            assert_eq!(remote.written_by, Some(WrittenBy::AnotherMember));
            for output in [local, remote] {
                assert_eq!(
                    output.uri,
                    Some(format!("proxiima://memory/{}", output.memory))
                );
                let wire = serde_json::to_value(output).expect("wire output");
                assert_eq!(wire["by"], serde_json::json!(writer.by));
                assert_eq!(wire.get("via"), Some(&serde_json::json!(writer.via)));
            }
        }
    }

    /// A Fact answers both times; an Abstraction answers its write time and
    /// no occurrence time, in the RFC 3339 form a search hit gives.
    #[test]
    fn memory_output_carries_the_write_time_on_every_kind() {
        let ctx = ctx_for(UserId::new(uuid::Uuid::from_u128(1)), Vec::new());
        let written = time::OffsetDateTime::UNIX_EPOCH + time::Duration::days(10);
        let snapshot = |kind, occurred_at| MemorySnapshot {
            memory_id: MemoryId::new(crate::new_memory_uuid(0)),
            earlier: Vec::new(),
            series: crate::SeriesHandle::new(crate::new_memory_uuid(0)),
            kind,
            schema_id: SchemaId::new("core/agent-note-v1".into()),
            schema_version: SchemaVersion::new(1),
            owner: ctx.owner(),
            writer: WriterAttribution {
                by: uuid::Uuid::from_u128(2),
                via: None,
            },
            created_at: written,
            occurred_at,
            text: None,
            tags: Vec::new(),
            payload: None,
            guided_by: Vec::new(),
        };
        let observed = written - time::Duration::days(3);
        let fact =
            project_memory_snapshot(&ctx, snapshot(EntityKind::Fact, Some(observed)), None, None)
                .expect("fact projection");
        let abstraction =
            project_memory_snapshot(&ctx, snapshot(EntityKind::Abstraction, None), None, None)
                .expect("abstraction projection");
        let remote = project_remote_memory(
            &ctx,
            RemoteMemory {
                created_at: written,
                occurred_at: None,
                kind: EntityKind::Abstraction,
                ..RemoteMemory::fixture(crate::new_memory_uuid(1))
            },
        );
        let rfc3339 = |time: time::OffsetDateTime| {
            time.format(&time::format_description::well_known::Rfc3339)
                .expect("RFC 3339")
        };
        let fact = serde_json::to_value(fact).expect("fact wire");
        assert_eq!(fact["created_at"], rfc3339(written));
        assert_eq!(fact["occurred_at"], rfc3339(observed));
        for output in [abstraction, remote] {
            let wire = serde_json::to_value(output).expect("abstraction wire");
            assert_eq!(wire["created_at"], rfc3339(written));
            assert!(wire.get("occurred_at").is_none(), "{wire}");
        }
    }

    #[test]
    fn remote_memory_output_forwards_schema_version() {
        let ctx = ctx_for(UserId::new(uuid::Uuid::from_u128(1)), Vec::new());
        let mut remote_memory = RemoteMemory::fixture(crate::new_memory_uuid(1));
        remote_memory.schema_version = SchemaVersion::new(3);

        assert_eq!(project_remote_memory(&ctx, remote_memory).schema_version, 3);
    }

    #[test]
    fn memory_output_schema_requires_the_nullable_caller() {
        let schema = crate::catalog::schema::mcp_output_schema::<GetMemoryOutput>()
            .expect("memory output schema");
        let required = schema["required"].as_array().expect("required fields");
        assert!(required.contains(&serde_json::json!("by")));
        assert!(required.contains(&serde_json::json!("via")));
        assert!(required.contains(&serde_json::json!("owner")));
        assert!(required.contains(&serde_json::json!("created_at")));
        assert!(!required.contains(&serde_json::json!("occurred_at")));
        assert_eq!(schema["properties"]["created_at"]["type"], "string");
        assert_eq!(schema["properties"]["by"]["type"], "string");
        assert_eq!(schema["properties"]["owner"]["type"], "string");
        assert_eq!(
            schema["properties"]["via"]["type"],
            serde_json::json!(["string", "null"])
        );
    }
}
