//! One rule for reads and writes (#387): a role acts on memory kind K of an
//! owner in a direction when its limit for that direction is at least K, and
//! on the owner's Goals by its Goal access, whatever its limits.
//!
//! Every preset plus four custom roles, both directions, all four kinds, on
//! every read surface and write verb, served by the runtime role
//! under owner RLS, and embedding backfill. Then direct SQL under a
//! Fact-only scope on every owner-keyed table. Upload and forget need S3: the
//! same run on a host with an object store, ignored without the S3 lane.

use crate::split_core_db;

use std::collections::BTreeSet;
use std::sync::Arc;

use proxiima::spiice::{NamedMigrator, SpiiceBundle};
use proxiima::{
    AppInfo, AuthzContext, BuiltProxiima, CoreMcpTools, FactWrite, GetMemoriesReadRequest,
    GetMemoryReadRequest, MemoryLineageDirection, MemoryLineageRequest, OwnerEraseOutcome,
    OwnerExportTarget, Proxiima, QueryRequest, S3RuntimeConfig, ServedSurface, SpiiceApp,
    ToolScope,
};
use proxiima_blob_s3::CitedBlobUploadPrepareTs;
use proxiima_core::SidecarPayload;
use proxiima_core::embedding::BoundEmbeddingClient;
use proxiima_core::error::{ErrorCode, ProtocolError};
use proxiima_core::storage_ports::{
    CitedBlobHeld, CitedBlobPort, CitedBlobService, CitedBlobStaged, CitedBlobUploadAborted,
    CitedBlobUploadPrepared,
};
use proxiima_core::test_fixtures::{ConstantEmbedding, TestEmbeddingRouter};
use proxiima_core::verbs::goal_write::{
    GoalAuthorship, GoalCreateRequest, GoalEvidenceRef, GoalMotivationRef, GoalTopologyWrite,
    IdempotencyKey,
};
use proxiima_core::verbs::idempotency::{ContentFingerprint, KeyScope, RequestKey};
use proxiima_core::{
    AccessCeiling, AgentNoteV1, AuthPath, DerivedMemory, EdgeTargetProjection, EntityKind,
    EntityRef, GoalAccess, GroupId, InterpretationV1, MemoryId, MemoryKind, MemoryTarget, OwnerId,
    OwnerImportError, OwnerRoles, Role, SeriesHandle, SimpleTextGoalV1, Speaker, SpiiceRegistry,
    StorageError, UploadedBlobPayload, UserId, UtteranceV1, WriterAttribution,
};
use proxiima_core::{PgIdent, SqlText};
use proxiima_pg_testkit::{db_url, split_role_urls};
use proxiima_storage_pg::test_fixtures;
use serde_json::{Value, json};
use split_core_db::clone_split_core_db;
use sqlx::{Acquire, PgPool};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

struct KindRuleApp;

impl SpiiceBundle for KindRuleApp {
    fn register(_: &mut SpiiceRegistry) -> Result<(), proxiima_core::SpiiceRegistryError> {
        Ok(())
    }

    fn migrators() -> Vec<NamedMigrator> {
        Vec::new()
    }
}

impl SpiiceApp for KindRuleApp {
    fn app_info() -> AppInfo {
        AppInfo {
            id: "kind-rule-test",
            title: "Kind Rule Test",
            version: "1",
        }
    }
}

const KINDS: [EntityKind; 4] = [
    EntityKind::Fact,
    EntityKind::Abstraction,
    EntityKind::Perspective,
    EntityKind::Goal,
];

/// Whether `role` writes `kind`: a memory kind up to its write limit, a Goal
/// when the role works Goals.
fn writes(role: Role, kind: EntityKind) -> bool {
    MemoryKind::of(kind).map_or(role.works_goals(), |kind| role.may_write(kind))
}

/// Every preset, plus limits below the top with and without Goal work.
fn roles() -> [(&'static str, Role); 10] {
    [
        ("viewer", Role::viewer()),
        ("ingest", Role::ingest()),
        ("editor", Role::editor()),
        ("admin", Role::admin()),
        (
            "new(P,A) works Goals",
            Role::new(AccessCeiling::Perspective, AccessCeiling::Abstraction)
                .expect("role")
                .with_goals(GoalAccess::Works),
        ),
        (
            "new(A,A)",
            Role::new(AccessCeiling::Abstraction, AccessCeiling::Abstraction).expect("role"),
        ),
        (
            "new(P,P) without Goals",
            Role::new(AccessCeiling::Perspective, AccessCeiling::Perspective).expect("role"),
        ),
        (
            "new(F,F) works Goals",
            Role::new(AccessCeiling::Fact, AccessCeiling::Fact)
                .expect("role")
                .with_goals(GoalAccess::Works),
        ),
        (
            "new(F,F) reads Goals",
            Role::new(AccessCeiling::Fact, AccessCeiling::Fact)
                .expect("role")
                .with_goals(GoalAccess::Reads),
        ),
        ("viewer who administers", Role::viewer().administering()),
    ]
}

/// A fresh member of `group` holding its widest relation. Goal work and a
/// lifecycle write are judged again against the member's stored membership,
/// so the role a test seals with [`context_of`] stays the limit.
async fn stored_member(admin: &PgPool, group: OwnerId) -> TestResult<UserId> {
    let member = UserId::new(Uuid::now_v7());
    test_fixtures::add_member(
        admin,
        group.as_group(),
        member,
        proxiima_core::Relation::Admin,
    )
    .await?;
    Ok(member)
}

/// [`context_of`] a [`stored_member`]: the context a write commits under.
async fn stored_context(admin: &PgPool, group: OwnerId, role: Role) -> TestResult<AuthzContext> {
    Ok(context_of(stored_member(admin, group).await?, group, role))
}

fn context(group: OwnerId, role: Role) -> AuthzContext {
    context_of(UserId::new(Uuid::now_v7()), group, role)
}

fn context_of(subject: UserId, group: OwnerId, role: Role) -> AuthzContext {
    proxiima_core::test_fixtures::authenticated_context(
        AuthzContext::for_subject_with_role(subject, [(group, role)], AuthPath::HostBearer)
            .with_tool_scope(ToolScope::All),
    )
}

async fn call(
    tools: &CoreMcpTools,
    authz: &AuthzContext,
    owner: OwnerId,
    name: &str,
    args: Value,
) -> Result<Value, proxiima::CoreMcpError> {
    tools
        .call_core_tool(
            authz.clone(),
            owner,
            Some("test-model".to_string()),
            name,
            args,
        )
        .await
}

fn handle_id(value: &Value) -> TestResult<Uuid> {
    let handle = value["handle"].as_str().ok_or("handle")?;
    let id = handle;
    Ok(id.parse()?)
}

struct Seeded {
    fact: Value,
    abstraction: Value,
    perspective: Value,
    /// An Abstraction nothing pins, which the SQL check forgets and closes.
    unpinned: Value,
}

impl Seeded {
    fn ids(&self) -> TestResult<[(EntityKind, Uuid); 3]> {
        Ok([
            (EntityKind::Fact, handle_id(&self.fact)?),
            (EntityKind::Abstraction, handle_id(&self.abstraction)?),
            (EntityKind::Perspective, handle_id(&self.perspective)?),
        ])
    }
}

async fn remember(
    tools: &CoreMcpTools,
    authz: &AuthzContext,
    owner: OwnerId,
    title: &str,
) -> Result<Value, proxiima::CoreMcpError> {
    call(
        tools,
        authz,
        owner,
        "core_remember",
        json!({"title": title, "body": "kindrule body", "tags": []}),
    )
    .await
}

async fn derive(
    tools: &CoreMcpTools,
    authz: &AuthzContext,
    owner: OwnerId,
    (kind, title): (EntityKind, &str),
    source: &Value,
) -> Result<Value, proxiima::CoreMcpError> {
    call(
        tools,
        authz,
        owner,
        "core_derive",
        json!({
            "kind": kind.as_str(),
            "title": format!("kindrule {title}"),
            "body": "kindrule derived body",
            "tags": [],
            "source_handles": [source["handle"]],
            "model_id": "test-model",
        }),
    )
    .await
}

async fn set_goal(
    tools: &CoreMcpTools,
    authz: &AuthzContext,
    owner: OwnerId,
    seeded: Option<&Seeded>,
) -> Result<Value, proxiima::CoreMcpError> {
    let mut args = json!({
        "action": "set",
        "schema_id": "core/simple-text-v1",
        "title": "kindrule goal",
        "text": "kindrule goal",
        "body": {},
    });
    // A Goal names evidence and motivation only a role that reads them may name.
    if let Some(seeded) = seeded {
        args["evidence"] = json!([seeded.abstraction["handle"]]);
        args["motivated_by"] = json!([seeded.perspective["handle"]]);
    }
    call(tools, authz, owner, "core_goal", args).await
}

/// A Fact, an Abstraction over it, a Perspective over that and a Goal
/// assigned to the Perspective, all written by an admin of `group`.
async fn seed(tools: &CoreMcpTools, pool: &PgPool, group: OwnerId) -> TestResult<Seeded> {
    let admin = stored_context(pool, group, Role::admin()).await?;
    let fact = remember(tools, &admin, group, "kindrule fact").await?;
    let abstraction = derive(
        tools,
        &admin,
        group,
        (EntityKind::Abstraction, "abstraction"),
        &fact,
    )
    .await?;
    let perspective = derive(
        tools,
        &admin,
        group,
        (EntityKind::Perspective, "perspective"),
        &abstraction,
    )
    .await?;
    let unpinned = derive(
        tools,
        &admin,
        group,
        (EntityKind::Abstraction, "unpinned"),
        &fact,
    )
    .await?;
    let seeded = Seeded {
        fact,
        abstraction,
        perspective,
        unpinned,
    };
    set_goal(tools, &admin, group, Some(&seeded)).await?;
    call(
        tools,
        &admin,
        group,
        "core_interpret",
        json!({"claim": "kindrule interpretation", "confidence": 50,
               "subjects": [seeded.abstraction["handle"]]}),
    )
    .await?;
    call(
        tools,
        &admin,
        group,
        "core_goal",
        json!({
            "action": "set",
            "schema_id": "core/task-v1",
            "title": "kindrule task",
            "text": "kindrule task",
            "body": {"due_at": null, "priority": "High"},
            "evidence": [seeded.abstraction["handle"]],
            "motivated_by": [seeded.perspective["handle"]],
        }),
    )
    .await?;
    Ok(seeded)
}

/// Vectors for every seeded memory, written before the route has a client so
/// no background job races them (as `core_mcp_pg/hybrid_search.rs`).
async fn embed(admin: &PgPool, seeded: &Seeded, owner: OwnerId) -> TestResult {
    for (kind, t) in seeded.ids()? {
        test_fixtures::create_embedding(
            admin,
            owner,
            proxiima_core::EmbeddableEntityRef::Memory {
                kind: proxiima_core::MemoryKind::of(kind).expect("seeded memory layer"),
                memory_id: MemoryId::new(t),
            },
            "test-embed",
            1,
        )
        .await?;
    }
    Ok(())
}

fn hidden(error: &ProtocolError) -> bool {
    matches!(error.code, ErrorCode::NotFound)
}

/// Every read surface for one role: what it returns is exactly the readable
/// kinds, and a row of an unreadable kind is `NotFound`.
async fn assert_reads(
    built: &BuiltProxiima,
    tools: &CoreMcpTools,
    group: OwnerId,
    name: &str,
    role: Role,
    seeded: &Seeded,
) -> TestResult {
    let authz = context(group, role);
    assert_reads_as(built, tools, group, name, role, &authz, seeded).await
}

/// [`assert_reads`] for `authz`, a context that reads `group` at `role`.
#[expect(clippy::too_many_lines, reason = "one role, every read surface")]
async fn assert_reads_as(
    built: &BuiltProxiima,
    tools: &CoreMcpTools,
    group: OwnerId,
    name: &str,
    role: Role,
    authz: &AuthzContext,
    seeded: &Seeded,
) -> TestResult {
    let authz = authz.clone();
    let engine = built.host().engine();
    let readable = |kind: EntityKind| role.may_read_entry(kind);
    let ids = seeded.ids()?;

    let check_kinds = |hits: &[Value], mode: &str| -> TestResult {
        for hit in hits {
            let kind = hit["kind"].as_str().ok_or("kind")?;
            assert!(
                KINDS.iter().any(|k| k.as_str() == kind && readable(*k)),
                "{name} {mode} returned a {kind}"
            );
        }
        Ok(())
    };
    for mode in ["lexical", "semantic", "hybrid"] {
        let out = call(
            tools,
            &authz,
            group,
            "core_search_memories",
            json!({"query": "kindrule", "mode": mode, "limit": 50,
                   "neighbor_edges": "structural"}),
        )
        .await?;
        assert_eq!(out["degraded_to_lexical"], false, "{name} {mode}");
        let hits = out["memories"].as_array().ok_or("memories")?;
        check_kinds(hits, mode)?;
        for (kind, t) in ids {
            let found = hits.iter().any(|hit| hit["memory"] == t.to_string());
            assert_eq!(found, readable(kind), "{name} {mode} finds the {kind:?}");
        }
        let edges = serde_json::to_string(&out["neighbor_edges"])?;
        for (kind, t) in ids {
            if !readable(kind) {
                assert!(
                    !edges.contains(&t.to_string()),
                    "{name} {mode} edge names {kind:?}"
                );
            }
        }
    }

    // A recency window counts only rows the role reads. A page may hit the
    // answer byte limit first, so follow its cursor up to the same logical end.
    let listed = async |skip: usize, limit: usize| -> TestResult<Vec<Value>> {
        let mut args = json!({"order": "recency"});
        if skip > 0 {
            args["skip"] = json!(skip);
        }
        let mut memories = Vec::new();
        while memories.len() < limit {
            args["limit"] = json!(limit - memories.len());
            let page = call(tools, &authz, group, "core_search_memories", args.clone()).await?;
            let hits = page["memories"].as_array().ok_or("memories")?;
            check_kinds(hits, "recency")?;
            memories.extend(hits.iter().map(|hit| hit["memory"].clone()));
            assert!(memories.len() <= limit, "{name} recency limit");
            let Some(cursor) = page["next_cursor"].as_str() else {
                break;
            };
            assert!(!hits.is_empty(), "{name} recency made no progress");
            args["cursor"] = json!(cursor);
        }
        Ok(memories)
    };
    let whole = listed(0, 50).await?;
    let window = listed(1, 49).await?;
    assert_eq!(window, whole.get(1..).unwrap_or_default(), "{name} window");

    for (kind, t) in ids {
        let read = engine
            .get_memory(
                &authz,
                &GetMemoryReadRequest {
                    memory_id: MemoryId::new(t),
                    neighbor_edges: proxiima::NeighborEdges::Structural,
                    at: proxiima::host::ReadAt::Version,
                },
            )
            .await;
        match read {
            Ok(response) => {
                assert!(readable(kind), "{name} reads a {kind:?}");
                assert_eq!(response.memory.map(|m| m.kind), Some(kind));
                for edge in response.neighbor_edges {
                    assert!(readable(edge.source.kind()), "{name} neighbour {edge:?}");
                    if let EdgeTargetProjection::Visible { target } = edge.target {
                        assert!(readable(target.kind()), "{name} neighbour {edge:?}");
                    }
                }
            }
            Err(error) => {
                assert!(
                    !readable(kind) && hidden(&error),
                    "{name} {kind:?}: {error}"
                );
            }
        }
    }
    let fact = MemoryId::new(ids[0].1);
    let neighbours = engine
        .get_memory(
            &authz,
            &GetMemoryReadRequest {
                memory_id: fact,
                neighbor_edges: proxiima::NeighborEdges::Structural,
                at: proxiima::host::ReadAt::Version,
            },
        )
        .await?
        .neighbor_edges;
    let from_abstraction = neighbours
        .iter()
        .any(|edge| edge.source.entity() == EntityRef::Memory(MemoryId::new(ids[1].1)));
    assert_eq!(
        from_abstraction,
        readable(EntityKind::Abstraction),
        "{name} sees the Abstraction's origin pin"
    );

    let batch = engine
        .get_memories(
            &authz,
            &GetMemoriesReadRequest {
                memory_ids: ids.iter().map(|(_, t)| MemoryId::new(*t)).collect(),
            },
        )
        .await?;
    let batch: BTreeSet<_> = batch.memories.iter().map(|m| m.kind.as_str()).collect();
    let expected: BTreeSet<_> = ids
        .iter()
        .filter(|(kind, _)| readable(*kind))
        .map(|(kind, _)| kind.as_str())
        .collect();
    assert_eq!(batch, expected, "{name} batch read");

    let descendants = engine
        .walk_memory_lineage(
            &authz,
            &MemoryLineageRequest {
                owner: group,
                start_memory_id: fact,
                direction: MemoryLineageDirection::Descendants,
                edges: proxiima::EdgeScope::Structural,
                depth: 4,
                limit: 100,
                after: None,
            },
        )
        .await?;
    for node in &descendants.nodes {
        assert!(
            readable(node.kind.entity_kind()),
            "{name} lineage node {node:?}"
        );
    }
    for (kind, t) in &ids[1..] {
        let reached = descendants
            .nodes
            .iter()
            .any(|node| node.memory_id == MemoryId::new(*t));
        assert_eq!(reached, readable(*kind), "{name} lineage reaches {kind:?}");
    }
    let ancestors = engine
        .walk_memory_lineage(
            &authz,
            &MemoryLineageRequest {
                owner: group,
                start_memory_id: MemoryId::new(ids[2].1),
                direction: MemoryLineageDirection::Ancestors,
                edges: proxiima::EdgeScope::Structural,
                depth: 4,
                limit: 100,
                after: None,
            },
        )
        .await;
    // A visible start projects itself at distance 0: an empty walk is the
    // engine's absent-or-invisible, which the wire reports as NotFound.
    match ancestors {
        Ok(walk) if walk.nodes.is_empty() => {
            assert!(!readable(EntityKind::Perspective), "{name} walks nowhere");
        }
        Ok(walk) => {
            assert!(
                readable(EntityKind::Perspective),
                "{name} walks from a Perspective"
            );
            assert!(
                walk.nodes
                    .iter()
                    .all(|node| readable(node.kind.entity_kind()))
            );
        }
        Err(error) => assert!(
            !readable(EntityKind::Perspective) && hidden(&error),
            "{name} walk: {error}"
        ),
    }

    let memories = engine.query(&authz, &QueryRequest::readable()).await?;
    let seen: BTreeSet<_> = memories.memories.iter().map(|m| m.kind.as_str()).collect();
    let expected: BTreeSet<_> = KINDS[..3]
        .iter()
        .filter(|kind| readable(**kind))
        .map(|kind| kind.as_str())
        .collect();
    assert_eq!(seen, expected, "{name} query");
    for edge in &memories.edges {
        assert!(readable(edge.source.kind()), "{name} query edge {edge:?}");
    }
    let goals = engine
        .query(
            &authz,
            &QueryRequest {
                entity_kind: Some(EntityKind::Goal),
                ..QueryRequest::readable()
            },
        )
        .await?;
    assert_eq!(
        goals.goals.iter().any(|goal| goal.title == "kindrule goal"),
        readable(EntityKind::Goal),
        "{name} goal read"
    );

    // Counts follow the one rule: a kind the role cannot read counts zero,
    // the others count what an admin of the same group counts.
    let mut everything = engine.memory_counts(&context(group, Role::admin())).await?;
    let mut counted = engine.memory_counts(&authz).await?;
    for kind in KINDS {
        assert!(*everything.slot(kind) > 0, "{name} the seed holds {kind:?}");
        let expected = if readable(kind) {
            *everything.slot(kind)
        } else {
            0
        };
        assert_eq!(*counted.slot(kind), expected, "{name} counts {kind:?}");
    }
    Ok(())
}

/// Every write verb for one role succeeds exactly when its write limit
/// covers the kind it writes.
async fn assert_writes(
    tools: &CoreMcpTools,
    admin: &PgPool,
    group: OwnerId,
    name: &str,
    role: Role,
    seeded: &Seeded,
) -> TestResult {
    let authz = context_of(stored_member(admin, group).await?, group, role);
    let writes = |kind: EntityKind| writes(role, kind);

    let fact = remember(tools, &authz, group, &format!("{name} fact")).await;
    assert_eq!(
        fact.is_ok(),
        writes(EntityKind::Fact),
        "{name} Fact: {fact:?}"
    );
    let abstraction = derive(
        tools,
        &authz,
        group,
        (EntityKind::Abstraction, &format!("{name} abstraction")),
        &seeded.fact,
    )
    .await;
    assert_eq!(
        abstraction.is_ok(),
        writes(EntityKind::Abstraction),
        "{name} Abstraction: {abstraction:?}"
    );
    let perspective = derive(
        tools,
        &authz,
        group,
        (EntityKind::Perspective, &format!("{name} perspective")),
        &seeded.abstraction,
    )
    .await;
    assert_eq!(
        perspective.is_ok(),
        writes(EntityKind::Perspective),
        "{name} Perspective: {perspective:?}"
    );
    let goal = set_goal(
        tools,
        &authz,
        group,
        role.may_read(MemoryKind::Perspective).then_some(seeded),
    )
    .await;
    assert_eq!(
        goal.is_ok(),
        writes(EntityKind::Goal),
        "{name} Goal: {goal:?}"
    );
    // The tool gate decides by Goal access and by no memory limit: it
    // refuses `new(P,P) without Goals` and passes `new(F,F) works Goals` on.
    let refused_at_the_gate = matches!(goal, Err(proxiima::CoreMcpError::NotAuthorized(_)));
    assert_eq!(
        refused_at_the_gate,
        !role.works_goals(),
        "{name} Goal: {goal:?}"
    );
    Ok(())
}

/// A blob port that stages whatever it is asked to: completion then runs the
/// engine's own gate and write path against Postgres, without S3.
#[derive(Debug)]
struct StagedBlobs {
    pool: PgPool,
}

#[async_trait::async_trait]
impl CitedBlobPort for StagedBlobs {
    async fn prepare_upload(
        &self,
        _: &AuthzContext,
        _: OwnerId,
        _: &str,
        _: &str,
        _: u64,
    ) -> Result<CitedBlobUploadPrepared, StorageError> {
        Err(StorageError::Internal("completion only".into()))
    }

    async fn stage_upload(
        &self,
        _: &AuthzContext,
        owner: OwnerId,
        upload_id: &str,
    ) -> Result<CitedBlobStaged, StorageError> {
        // A distinct address per upload: the upload id's bytes, twice.
        let id = Uuid::parse_str(upload_id).map_err(|e| StorageError::Internal(e.to_string()))?;
        let mut content_hash = [0_u8; 32];
        content_hash[..16].copy_from_slice(id.as_bytes());
        content_hash[16..].copy_from_slice(id.as_bytes());
        // Raw INSERT: no write path for blob_uploads reachable here (no object store).
        // Match real staging's transfer row; Engine completion now settles it
        // atomically with the cited Fact. The role assertions below stay intact.
        sqlx::query(
            "INSERT INTO proxiima_core.blob_uploads
                (upload_id, owner_id, bucket, object_store, object_key, filename, mime,
                 expected_byte_len, content_hash, sha256, expires_at)
             VALUES ($1, $2, 'kindrule', 's3:aws/kindrule', $3, 'kindrule.txt', 'text/plain',
                     8, $4, $4, now() + interval '1 hour')",
        )
        .bind(id)
        .bind(owner.into_inner())
        .bind(format!("objects/{upload_id}"))
        .bind(&content_hash[..])
        .execute(&self.pool)
        .await
        .map_err(|error| StorageError::Internal(error.to_string()))?;
        Ok(CitedBlobStaged {
            payload: UploadedBlobPayload {
                content_hash,
                bucket: "kindrule".into(),
                object_key: format!("objects/{upload_id}"),
                sha256: content_hash,
                byte_len: 8,
                mime: "text/plain".into(),
                filename: "kindrule.txt".into(),
                etag: None,
                uploaded_at: time::OffsetDateTime::now_utc(),
            },
            already_completed: None,
            reuse: proxiima_core::storage_ports::ReuseProposal::own_object(),
        })
    }

    async fn finish_upload(
        &self,
        _: &AuthzContext,
        _: OwnerId,
        _: &str,
        _: Uuid,
    ) -> Result<(), StorageError> {
        Ok(())
    }

    async fn propose_reuse(
        &self,
        authz: &AuthzContext,
        owner: OwnerId,
        upload_id: &str,
    ) -> Result<proxiima_core::storage_ports::ReuseProposal, StorageError> {
        let _ = (authz, owner, upload_id);
        Ok(proxiima_core::storage_ports::ReuseProposal::own_object())
    }

    async fn abort_upload(
        &self,
        _: &AuthzContext,
        _: OwnerId,
        _: &str,
    ) -> Result<CitedBlobUploadAborted, StorageError> {
        Ok(CitedBlobUploadAborted { aborted: true })
    }

    async fn find_held_blobs(
        &self,
        _: &AuthzContext,
        _: OwnerId,
        _: &[[u8; 32]],
    ) -> Result<Vec<CitedBlobHeld>, StorageError> {
        Ok(Vec::new())
    }
}

/// An upload Fact is a Fact write: completion succeeds exactly for the roles
/// that write Facts, `Role::ingest()` included.
async fn assert_upload(
    built: &BuiltProxiima,
    admin: &PgPool,
    group: OwnerId,
    name: &str,
    role: Role,
) {
    let service = CitedBlobService::new(Arc::new(StagedBlobs {
        pool: admin.clone(),
    }));
    // The upload Fact's owner is the one writable owner of the context, so
    // the caller narrows to the space first, as `core_upload` does.
    let authz = stored_context(admin, group, role)
        .await
        .expect("the member is stored")
        .narrowed_to_owner(group)
        .expect("the role names the group");
    let completed = built
        .host()
        .engine()
        .complete_upload_as_fact(&service, &authz, group, &Uuid::now_v7().to_string(), &[])
        .await;
    assert_eq!(
        completed.is_ok(),
        role.may_write(MemoryKind::Fact),
        "{name} upload: {completed:?}"
    );
}

/// Upload through S3 and forget: the S3-backed write verbs.
async fn assert_s3_writes(
    built: &BuiltProxiima,
    tools: &CoreMcpTools,
    admin_pool: &PgPool,
    group: OwnerId,
    name: &str,
    role: Role,
) -> TestResult {
    let body = format!("kindrule upload {name}");
    let authz = stored_context(admin_pool, group, role)
        .await?
        .narrowed_to_owner(group)
        .expect("the role names the group");
    let store = built.blobs().ok_or("S3 configured")?;
    let upload: TestResult = async {
        let prepared = store
            .prepare_upload(
                &authz,
                CitedBlobUploadPrepareTs {
                    owner: group,
                    filename: "kindrule.txt".into(),
                    mime: "text/plain".into(),
                    byte_len: body.len() as u64,
                },
            )
            .await?;
        // The holder's presigned PUT; the purge store only deletes (#488).
        let config = S3RuntimeConfig {
            force_path_style: true,
            ..S3RuntimeConfig::from_env()?
        };
        config
            .client()
            .put_object()
            .bucket(&config.bucket)
            .key(format!("pending/{}", prepared.upload_id))
            .body(body.as_bytes().to_vec().into())
            .send()
            .await?;
        let service = CitedBlobService::new(Arc::new(store.clone()));
        built
            .host()
            .engine()
            .complete_upload_as_fact(&service, &authz, group, &prepared.upload_id, &[])
            .await?;
        Ok(())
    }
    .await;
    assert_eq!(
        upload.is_ok(),
        role.may_write(MemoryKind::Fact),
        "{name} upload: {upload:?}"
    );

    // Fresh rows with no dependants, so each forget stands alone.
    let admin = stored_context(admin_pool, group, Role::admin()).await?;
    let fact = remember(tools, &admin, group, &format!("{name} forget fact")).await?;
    let base = remember(tools, &admin, group, &format!("{name} forget base")).await?;
    let abstraction = derive(
        tools,
        &admin,
        group,
        (
            EntityKind::Abstraction,
            &format!("{name} forget abstraction"),
        ),
        &base,
    )
    .await?;
    let grounding = derive(
        tools,
        &admin,
        group,
        (EntityKind::Abstraction, &format!("{name} forget grounding")),
        &base,
    )
    .await?;
    let perspective = derive(
        tools,
        &admin,
        group,
        (
            EntityKind::Perspective,
            &format!("{name} forget perspective"),
        ),
        &grounding,
    )
    .await?;
    let forgetter = stored_member(admin_pool, group).await?;
    for (kind, target) in [
        (EntityKind::Perspective, perspective),
        (EntityKind::Abstraction, abstraction),
        (EntityKind::Fact, fact),
    ] {
        let forgot = call(
            tools,
            &context_of(forgetter, group, role),
            group,
            "core_forget",
            json!({"memory": target["handle"]}),
        )
        .await;
        assert_eq!(
            forgot.is_ok(),
            writes(role, kind),
            "{name} forget {kind:?}: {forgot:?}"
        );
    }
    Ok(())
}

/// Embedding backfill queues exactly the kinds up to the caller's write
/// limit, and Goals where the caller works them: a readable row above it is
/// skipped, not refused mid-batch by the kind-scoped job policy. The call asks
/// for Fact write first, so a role without it queues nothing. Each role
/// backfills a space nothing has a vector in yet; a job the worker drains
/// first leaves a vector head there (written before the job is deleted), so
/// either one counts.
async fn assert_backfill(
    built: &BuiltProxiima,
    admin: &PgPool,
    router: &TestEmbeddingRouter,
    group: OwnerId,
) -> TestResult {
    for (index, (name, role)) in roles().into_iter().enumerate() {
        let model = format!("kindrule-backfill-{index}");
        router.set_default(BoundEmbeddingClient::bind(Arc::new(
            ConstantEmbedding::prefixed(model.clone(), &[1.0, 0.0, 0.0]),
        ))?);
        let queued = built
            .host()
            .engine()
            .backfill_missing_embeddings(&stored_context(admin, group, role).await?, &group, 1_000)
            .await;
        let kinds: Vec<String> = sqlx::query_scalar(
            "SELECT e.kind
               FROM (SELECT t, kind::text FROM proxiima_core.memory WHERE owner_id = $1
                     UNION ALL
                     SELECT t, 'goal' FROM proxiima_core.goal WHERE owner_id = $1) e
              WHERE EXISTS (SELECT 1 FROM proxiima_core.embedding_jobs j
                             WHERE j.entity_id = e.t AND j.model_id = $2)
                 OR EXISTS (SELECT 1 FROM proxiima_core.embedding_heads h
                             WHERE h.entity_id = e.t AND h.model_id = $2)",
        )
        .bind(group.into_inner())
        .bind(&model)
        .fetch_all(admin)
        .await?;
        let touched: BTreeSet<&str> = kinds.iter().map(String::as_str).collect();
        let expected: BTreeSet<&str> = [
            (EntityKind::Fact, "fact"),
            (EntityKind::Abstraction, "abstraction"),
            (EntityKind::Perspective, "perspective"),
            (EntityKind::Goal, "goal"),
        ]
        .into_iter()
        .filter(|(kind, _)| role.may_write(MemoryKind::Fact) && writes(role, *kind))
        .map(|(_, stored)| stored)
        .collect();
        assert_eq!(touched, expected, "{name} backfill: {queued:?}");
        match queued {
            Ok(count) => {
                assert!(role.may_write(MemoryKind::Fact), "{name}");
                assert_eq!(count, kinds.len(), "{name}");
            }
            Err(error) => {
                assert!(!role.may_write(MemoryKind::Fact), "{name}: {error:?}");
                assert_eq!(error.code, ErrorCode::Forbidden, "{name}: {error:?}");
            }
        }
    }
    Ok(())
}

async fn boot(
    database: &str,
    owner: OwnerId,
    router: Arc<TestEmbeddingRouter>,
    s3: Option<S3RuntimeConfig>,
) -> TestResult<BuiltProxiima> {
    let (runtime_url, platform_url) = split_role_urls(database).await?;
    let mut app = Proxiima::<KindRuleApp>::app().configure(|b| {
        b.database_url(runtime_url)
            .store_number(0)
            .platform_database_url(platform_url)
            .owner(owner)
            .served_surface(ServedSurface::All)
            .embedding_router(router)
    });
    if let Some(s3) = s3 {
        app = app.configure(|b| b.s3(s3));
    }
    Ok(app.build().await?)
}

#[tokio::test]
async fn every_role_reads_and_writes_exactly_up_to_its_limit() -> TestResult {
    every_role_acts_exactly_up_to_its_limit("proxiima_kind_rule", None).await
}

/// The same run on a host with an object store, which adds upload and forget.
#[tokio::test]
#[ignore = "needs the S3 lane: set PROXIIMA_S3_*"]
async fn every_role_uploads_and_forgets_exactly_up_to_its_limit() -> TestResult {
    let s3 = S3RuntimeConfig {
        force_path_style: true,
        ..S3RuntimeConfig::from_env()?
    };
    every_role_acts_exactly_up_to_its_limit("proxiima_kind_rule_s3", Some(s3)).await
}

async fn every_role_acts_exactly_up_to_its_limit(
    database_prefix: &str,
    s3: Option<S3RuntimeConfig>,
) -> TestResult {
    let split_db = clone_split_core_db(database_prefix).await?;
    let database = split_db.name().to_owned();
    let result: TestResult = async {
        let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
        let router = Arc::new(TestEmbeddingRouter::default());
        let with_s3 = s3.is_some();
        let built = boot(&database, group, router.clone(), s3).await?;
        let tools = built.host().core_mcp_tools();
        let admin = PgPool::connect(&db_url(&database)).await?;
        // A registered group, so a member's membership rows can exist.
        test_fixtures::create_group(&admin, group.as_group()).await?;
        let seeded = seed(&tools, &admin, group).await?;
        embed(&admin, &seeded, group).await?;
        router.set_default(BoundEmbeddingClient::bind(Arc::new(
            ConstantEmbedding::prefixed("test-embed", &[1.0, 0.0, 0.0]),
        ))?);

        for (name, role) in roles() {
            assert_reads(&built, &tools, group, name, role, &seeded).await?;
            assert_writes(&tools, &admin, group, name, role, &seeded).await?;
            assert_upload(&built, &admin, group, name, role).await;
            if with_s3 {
                assert_s3_writes(&built, &tools, &admin, group, name, role).await?;
            }
        }

        assert_backfill(&built, &admin, &router, group).await?;
        assert_fact_scope_sql(&database, &admin, group, &seeded).await?;
        admin.close().await;
        built.shutdown().await;
        Ok(())
    }
    .await;
    result
}

/// A forwarder's policy: `forwarder` acts for `owner` as an editor.
struct EditorForwarder {
    forwarder: UserId,
    owner: OwnerId,
}

#[async_trait::async_trait]
impl proxiima_core::OwnerAccessPort for EditorForwarder {
    async fn resolve_roles_for_subject(
        &self,
        _subject: UserId,
    ) -> Result<OwnerRoles, proxiima_core::AccessError> {
        Err(proxiima_core::AccessError::Resolution(
            "a forwarder enumerates no memberships".into(),
        ))
    }

    fn is_forwarder(&self, subject: UserId) -> Result<bool, proxiima_core::AccessError> {
        Ok(subject == self.forwarder)
    }

    async fn resolve_forwarded_owner_role(
        &self,
        subject: UserId,
        owner: OwnerId,
    ) -> Result<Option<proxiima_core::ForwardedOwner>, proxiima_core::AccessError> {
        Ok(
            (subject == self.forwarder && owner == self.owner).then_some(
                proxiima_core::ForwardedOwner::Group(proxiima_core::ForwarderRole::Editor),
            ),
        )
    }
}

/// An editor forwarder's verified credential for `group` that claims `read`
/// and `goals`, bound at the edge.
async fn forwarded(group: OwnerId, read: AccessCeiling, goals: GoalAccess) -> Option<AuthzContext> {
    let forwarder = UserId::new(Uuid::now_v7());
    let port = EditorForwarder {
        forwarder,
        owner: group,
    };
    match proxiima_core::test_fixtures::authenticated_context(
        AuthzContext::from_verified_forwarded_owner(
            forwarder,
            group,
            proxiima_core::ForwardedReach { read, goals },
            proxiima_core::WriterAttribution {
                by: Uuid::now_v7(),
                via: None,
            },
        )
        .with_tool_scope(ToolScope::All),
    )
    .bind_forwarded_owner(&port, group)
    .await
    {
        Ok(proxiima_core::ForwardedBinding::Registered(context)) => Some(context),
        Ok(proxiima_core::ForwardedBinding::Unregistered(_)) | Err(_) => None,
    }
}

/// `Proxiima.Authentication.forwardedReadLimit`: an editor forwarder whose
/// credential claims a read ceiling reads every surface exactly as a member
/// at that limit does. Under a Fact ceiling, the search limit cuts only
/// Facts, a lineage page and its cursor name no other memory, and the
/// citation read of a Perspective answers as for a missing memory.
#[tokio::test]
async fn a_forwarded_read_ceiling_reads_exactly_up_to_its_limit() -> TestResult {
    let split_db = clone_split_core_db("proxiima_kind_rule_forwarded").await?;
    let database = split_db.name().to_owned();
    let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
    let router = Arc::new(TestEmbeddingRouter::default());
    let built = boot(&database, group, router.clone(), None).await?;
    let tools = built.host().core_mcp_tools();
    let admin = PgPool::connect(&db_url(&database)).await?;
    test_fixtures::create_group(&admin, group.as_group()).await?;
    let seeded = seed(&tools, &admin, group).await?;
    embed(&admin, &seeded, group).await?;
    router.set_default(BoundEmbeddingClient::bind(Arc::new(
        ConstantEmbedding::prefixed("test-embed", &[1.0, 0.0, 0.0]),
    ))?);

    for (read, goals) in [
        AccessCeiling::Fact,
        AccessCeiling::Abstraction,
        AccessCeiling::Perspective,
    ]
    .into_iter()
    .flat_map(|read| [GoalAccess::None, GoalAccess::Reads].map(|goals| (read, goals)))
    {
        let name = format!("editor forwarder at {read:?}, Goals {goals:?}");
        let authz = forwarded(group, read, goals)
            .await
            .ok_or("the claim binds")?;
        let role = Role::new(read, read)?.with_goals(goals);
        assert_eq!(authz.role_for_owner(&group), Some(role), "{name}");
        assert_reads_as(&built, &tools, group, &name, role, &authz, &seeded).await?;
    }
    assert!(
        forwarded(group, AccessCeiling::None, GoalAccess::Reads)
            .await
            .is_none_or(|authz| !authz.may_read(&group, MemoryKind::Fact)),
        "a ceiling of none reads nothing"
    );

    let facts = forwarded(group, AccessCeiling::Fact, GoalAccess::Reads)
        .await
        .ok_or("the claim binds")?;
    let engine = built.host().engine();
    let ids = seeded.ids()?;
    let fact = ids[0].1;
    let hidden = [ids[1].1, ids[2].1, handle_id(&seeded.unpinned)?].map(|id| id.to_string());
    let names_hidden = |seen: &str| hidden.iter().any(|id| seen.contains(id.as_str()));

    // The newest memories are not Facts; the one-memory listing still finds the Fact.
    let newest = call(
        &tools,
        &facts,
        group,
        "core_search_memories",
        json!({"limit": 1, "order": "recency", "neighbor_edges": "structural"}),
    )
    .await?;
    assert_eq!(newest["memories"][0]["memory"], json!(fact.to_string()));
    assert!(!names_hidden(&newest.to_string()), "{newest}");

    // One edge per page from the Fact: no page and no cursor names another memory.
    let mut after = None;
    for _ in 0..16 {
        let page = engine
            .walk_memory_lineage(
                &facts,
                &MemoryLineageRequest {
                    owner: group,
                    start_memory_id: MemoryId::new(fact),
                    direction: MemoryLineageDirection::Descendants,
                    edges: proxiima::EdgeScope::Structural,
                    depth: 4,
                    limit: 1,
                    after,
                },
            )
            .await?;
        let seen = format!("{:?} {:?} {:?}", page.nodes, page.edges, page.next_cursor);
        assert!(!names_hidden(&seen), "{seen}");
        after = page.next_cursor;
        if after.is_none() {
            break;
        }
    }
    assert!(after.is_none(), "the walk ends");

    assert_citations_are_facts_read(&built, group, fact, ids[2].1).await?;

    admin.close().await;
    built.shutdown().await;
    Ok(())
}

/// A page that leaves edges for the next ends on one whose target its reader
/// may know, so no cursor names a memory above the forwarded read ceiling:
/// a Fact read-pinned to two Perspectives, walked and listed one edge a page.
#[tokio::test]
async fn a_forwarded_read_ceiling_pages_no_hidden_target_into_a_cursor() -> TestResult {
    let split_db = clone_split_core_db("proxiima_kind_rule_forwarded_pages").await?;
    let database = split_db.name().to_owned();
    let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
    let built = boot(
        &database,
        group,
        Arc::new(TestEmbeddingRouter::default()),
        None,
    )
    .await?;
    let tools = built.host().core_mcp_tools();
    let admin_pool = PgPool::connect(&db_url(&database)).await?;
    test_fixtures::create_group(&admin_pool, group.as_group()).await?;
    let seeded = seed(&tools, &admin_pool, group).await?;
    let admin = stored_context(&admin_pool, group, Role::admin()).await?;
    let second = derive(
        &tools,
        &admin,
        group,
        (EntityKind::Perspective, "second perspective"),
        &seeded.abstraction,
    )
    .await?;
    let hidden = [handle_id(&seeded.perspective)?, handle_id(&second)?];
    let reading = admin
        .clone()
        .with_read_set(proxiima::host::ReadSet::new(hidden.map(|memory| {
            proxiima::host::ReadPin::Local {
                memory: MemoryId::new(memory),
                space: group,
            }
        }))?)?;
    let reader = handle_id(&remember(&tools, &reading, group, "kindrule reader").await?)?;
    let names_hidden = |seen: &str| names_any(seen, &hidden);
    let facts = forwarded(group, AccessCeiling::Fact, GoalAccess::Reads)
        .await
        .ok_or("the claim binds")?;
    let engine = built.host().engine();

    // The served walk lists both read pins, redacted.
    assert!(served_walk_redacted(&tools, &facts, group, reader, &hidden).await? >= 2);

    // The engine walk and the edge listing page the same pins.
    let mut after = None;
    for _ in 0..8 {
        let page = engine
            .walk_memory_lineage(
                &facts,
                &MemoryLineageRequest {
                    owner: group,
                    start_memory_id: MemoryId::new(reader),
                    direction: MemoryLineageDirection::Ancestors,
                    edges: proxiima::EdgeScope::All,
                    depth: 4,
                    limit: 1,
                    after,
                },
            )
            .await?;
        let seen = format!("{:?} {:?} {:?}", page.nodes, page.edges, page.next_cursor);
        assert!(!names_hidden(&seen), "{seen}");
        assert!(
            page.edges
                .iter()
                .rev()
                .skip(1)
                .all(|edge| edge.edge.target == EdgeTargetProjection::Redacted),
            "{seen}"
        );
        after = page.next_cursor;
        if after.is_none() {
            break;
        }
    }
    assert!(after.is_none(), "the engine walk ends");
    assert_eq!(
        edges_listed_from(&built, &facts, reader, &hidden).await?,
        2,
        "both read pins are listed, redacted"
    );

    admin_pool.close().await;
    built.shutdown().await;
    Ok(())
}

/// `Proxiima.Authentication.forwardedGoalLimit`: a forwarder whose claim
/// reads every memory kind and no Goals reads a Perspective guided by a Goal
/// and learns nothing of the Goal, by the memory read, its neighbor edges or
/// a search; with Goal reads it names the Goal.
#[tokio::test]
async fn a_forwarded_goal_access_names_no_goal_beyond_it() -> TestResult {
    let split_db = clone_split_core_db("proxiima_kind_rule_forwarded_goals").await?;
    let database = split_db.name().to_owned();
    let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
    let built = boot(
        &database,
        group,
        Arc::new(TestEmbeddingRouter::default()),
        None,
    )
    .await?;
    let tools = built.host().core_mcp_tools();
    let admin_pool = PgPool::connect(&db_url(&database)).await?;
    test_fixtures::create_group(&admin_pool, group.as_group()).await?;
    let admin = stored_context(&admin_pool, group, Role::admin()).await?;
    let fact = remember(&tools, &admin, group, "kindrule guided fact").await?;
    let goal = set_goal(&tools, &admin, group, None).await?;
    let goal = goal["handle"].as_str().ok_or("a Goal handle")?.to_owned();
    let guided = call(
        &tools,
        &admin,
        group,
        "core_interpret",
        json!({"claim": "kindrule guided", "confidence": 50,
               "subjects": [fact["handle"]], "guided_by": [goal]}),
    )
    .await?;
    let guided = guided["handle"].as_str().ok_or("a handle")?.to_owned();

    for goals in [GoalAccess::None, GoalAccess::Reads] {
        let authz = forwarded(group, AccessCeiling::Perspective, goals)
            .await
            .ok_or("the claim binds")?;
        let read = tools
            .read_core_resource(
                authz.clone(),
                group,
                Some("test-model".to_string()),
                &format!("proxiima://memory/{guided}?neighbor_edges=structural"),
            )
            .await?;
        let search = call(
            &tools,
            &authz,
            group,
            "core_search_memories",
            json!({"limit": 10, "order": "recency", "neighbor_edges": "structural"}),
        )
        .await?;
        let reads_goals = goals != GoalAccess::None;
        // The guidance names the Goal only to a reader of Goals.
        let guidance = if reads_goals {
            json!([goal])
        } else {
            json!([])
        };
        assert_eq!(read["guided_by"], guidance, "{goals:?}: {read}");
        // The guided memory's edge to its Goal is listed by the read and by the search, its
        // target named to a reader of Goals and redacted to any other.
        for edges in [&read["neighbor_edges"], &search["neighbor_edges"]] {
            let targets: Vec<&str> = edges
                .as_array()
                .ok_or("neighbor edges")?
                .iter()
                .filter(|edge| edge["source"].as_str().is_some_and(|s| s.contains(&guided)))
                .filter_map(|edge| edge["target"].as_str())
                .collect();
            assert_eq!(
                targets.iter().any(|target| target.contains(&goal)),
                reads_goals,
                "{goals:?}: {edges}"
            );
            assert_eq!(
                targets.contains(&"redacted target"),
                !reads_goals,
                "{goals:?}: {edges}"
            );
        }
        assert_eq!(
            search.to_string().contains(&goal),
            reads_goals,
            "{goals:?}: {search}"
        );
    }

    admin_pool.close().await;
    built.shutdown().await;
    Ok(())
}

/// Whether `seen` names any of `hidden`.
fn names_any(seen: &str, hidden: &[Uuid]) -> bool {
    hidden.iter().any(|id| seen.contains(&id.to_string()))
}

/// The citation read answers only for a Fact its reader reads: under a Fact
/// ceiling a Perspective's answers as a missing memory's, and so it does
/// for a forwarder that reads the Perspective, since a citation is a Fact's.
async fn assert_citations_are_facts_read(
    built: &BuiltProxiima,
    group: OwnerId,
    fact: Uuid,
    perspective: Uuid,
) -> TestResult {
    let engine = built.host().engine();
    let citation = |authz: AuthzContext, id: Uuid| async move {
        engine
            .read_fact_citation(
                &authz,
                &proxiima::host::FactCitationReadRequest {
                    fact_memory_id: MemoryId::new(id),
                },
            )
            .await
    };
    let facts = forwarded(group, AccessCeiling::Fact, GoalAccess::Reads)
        .await
        .ok_or("the claim binds")?;
    let whole = forwarded(group, AccessCeiling::Perspective, GoalAccess::Reads)
        .await
        .ok_or("the claim binds")?;
    citation(facts.clone(), fact).await?;
    let missing = citation(facts.clone(), proxiima_core::new_memory_uuid(0))
        .await
        .expect_err("a missing memory");
    for authz in [facts, whole] {
        let answer = citation(authz, perspective)
            .await
            .expect_err("a Perspective is no Fact");
        assert_eq!(
            (answer.code, answer.message),
            (missing.code, missing.message.clone())
        );
    }
    Ok(())
}

/// The redacted edges of the served ancestors walk from `start`, one edge a
/// page, asserting that no page or cursor names a `hidden` memory and that a
/// page runs past its limit only over redacted edges. The cursor is a token,
/// read here as the JSON it wraps.
async fn served_walk_redacted(
    tools: &CoreMcpTools,
    authz: &AuthzContext,
    group: OwnerId,
    start: Uuid,
    hidden: &[Uuid],
) -> TestResult<usize> {
    let mut cursor: Option<String> = None;
    let mut redacted = 0;
    for _ in 0..8 {
        let query = cursor
            .as_ref()
            .map_or_else(String::new, |token| format!("&cursor={token}"));
        let page = tools
            .read_core_resource(
                authz.clone(),
                group,
                Some("test-model".to_string()),
                &format!("proxiima://memory/{start}/lineage?limit=1&edges=all{query}"),
            )
            .await?;
        let edges = page["edges"].as_array().ok_or("a page lists edges")?;
        let is_redacted = |edge: &Value| edge["target"] == "redacted target";
        assert!(edges.iter().rev().skip(1).all(is_redacted), "{page}");
        redacted += edges.iter().filter(|edge| is_redacted(edge)).count();
        assert!(!names_any(&page.to_string(), hidden), "{page}");
        cursor = page["next_cursor"].as_str().map(str::to_owned);
        let Some(token) = &cursor else {
            return Ok(redacted);
        };
        let wrapped: Value = proxiima_core::catalog::cursor::decode_token(token)
            .ok_or("a lineage cursor is a token")?;
        assert!(!names_any(&wrapped.to_string(), hidden), "{wrapped}");
    }
    Err("the served walk ends".into())
}

/// How many edges the edge listing from `source` holds, one edge a page,
/// asserting that no page or cursor names a `hidden` memory.
async fn edges_listed_from(
    built: &BuiltProxiima,
    authz: &AuthzContext,
    source: Uuid,
    hidden: &[Uuid],
) -> TestResult<usize> {
    let mut cursor = None;
    let mut listed = 0;
    for _ in 0..8 {
        let page = built
            .host()
            .engine()
            .read_edges(
                authz,
                &proxiima::host::EdgeReadRequest {
                    filter: proxiima::host::EdgeFilter {
                        kind: None,
                        source: Some(EntityRef::Memory(MemoryId::new(source))),
                        target: None,
                    },
                    limit: 1,
                    cursor,
                },
            )
            .await?;
        listed += page.edges.len();
        let seen = format!("{:?} {:?}", page.edges, page.next_cursor);
        assert!(!names_any(&seen, hidden), "{seen}");
        cursor = page.next_cursor;
        if cursor.is_none() {
            return Ok(listed);
        }
    }
    Err("the edge listing ends".into())
}

/// A context `for_system` or `for_system_with_writer` built drives a write
/// verb; a System context built any other way is refused before storage.
#[tokio::test]
async fn only_a_for_system_context_writes_as_system() -> TestResult {
    let split_db = clone_split_core_db("proxiima_kind_rule_system").await?;
    let database = split_db.name().to_owned();
    let result: TestResult = async {
        let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
        let built = boot(
            &database,
            group,
            Arc::new(TestEmbeddingRouter::default()),
            None,
        )
        .await?;
        let subject = UserId::new(Uuid::now_v7());
        let roles = OwnerRoles::for_subject(subject, [(group, Role::admin())])?;
        let note = |title: &str| AgentNoteV1 {
            note_id: Uuid::now_v7(),
            title: title.into(),
            body: "system write".into(),
            tags: Vec::new(),
            idempotency_key: None,
        };
        let engine = built.host().engine();

        let system = AuthzContext::for_system(built.system_authority(), roles.clone());
        let written = note("for_system");
        engine
            .ingest_fact(&system, FactWrite::new(group, "test/kind-rule", &written))
            .await?;

        let forged = AuthzContext::unsealed_system_for_tests(roles);
        let refused = note("forged");
        let error = engine
            .ingest_fact(&forged, FactWrite::new(group, "test/kind-rule", &refused))
            .await
            .expect_err("a System context not from for_system writes nothing");
        assert_eq!(error.code, ErrorCode::Forbidden, "{error}");
        built.shutdown().await;
        Ok(())
    }
    .await;
    result
}

/// A System write records the writer its context was sealed with: the one
/// the host gave the witness, else the subject with no caller. A writer
/// attested on a System-path context the witness did not seal writes
/// nothing. Replays `Proxiima.Authentication.systemWriteWriter` over each
/// `Proxiima.Authentication.SystemWriterSource` against the stored row, whose
/// writer is a `Proxiima.Authentication.SystemWriteRecord`
/// (`Proxiima.Authentication.only_the_witness_attests_a_system_writer`).
///
/// Each witness source is sealed under every
/// `Proxiima.Authentication.SystemHold`: the borrowed witness, and the owned
/// [`proxiima::SystemContextSealer`] inside a spawned task. A hold whose
/// `Proxiima.Authentication.systemHoldGrants` row grants no `systemWrite`
/// records `refused`.
#[tokio::test]
async fn a_system_write_records_the_writer_its_seal_names() -> TestResult {
    #[derive(serde::Deserialize)]
    struct Vector {
        #[serde(rename = "in")]
        input: [String; 1],
        out: String,
    }
    let vectors: Value =
        serde_json::from_str(include_str!("../../../core/tests/ledger_vectors.json"))?;
    let rows: Vec<Vector> =
        serde_json::from_value(vectors["Proxiima.Authentication.systemWriteWriter"].clone())?;
    assert_eq!(rows.len(), 3);
    let holds: Vec<(String, bool)> = hold_grants(&vectors)?
        .into_iter()
        .filter(|grant| grant.input[1] == "systemWrite")
        .map(
            |HoldGrant {
                 input: [hold, _],
                 out,
             }| (hold, out),
        )
        .collect();
    assert_eq!(holds.len(), 2);
    let split_db = clone_split_core_db("proxiima_kind_rule_system_writer").await?;
    let database = split_db.name().to_owned();
    let result: TestResult = async {
        let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
        let built = boot(
            &database,
            group,
            Arc::new(TestEmbeddingRouter::default()),
            None,
        )
        .await?;
        let admin = PgPool::connect(&db_url(&database)).await?;
        let subject = UserId::new(Uuid::now_v7());
        let roles = OwnerRoles::for_subject(subject, [(group, Role::admin())])?;
        let attested = WriterAttribution {
            by: Uuid::now_v7(),
            via: Some(Uuid::now_v7()),
        };
        let engine = built.host().engine();
        for Vector {
            input: [source],
            out,
        } in rows
        {
            let writer = match source.as_str() {
                "witnessAttested" => Some(attested),
                "witnessSubject" => None,
                "callerShaped" => {
                    let forged = AuthzContext::unsealed_system_for_tests(roles.clone())
                        .with_attested_writer(attested)
                        .ok_or("an unsealed context takes a writer")?;
                    let recorded =
                        recorded_writer(engine, &admin, group, &forged, subject, attested).await?;
                    assert_eq!(recorded, out, "{source}");
                    continue;
                }
                other => return Err(format!("unknown ledger source {other}").into()),
            };
            for (hold, writes) in &holds {
                let authz = sealed_under(&built, hold, roles.clone(), writer).await?;
                let recorded =
                    recorded_writer(engine, &admin, group, &authz, subject, attested).await?;
                let expected = if *writes { out.as_str() } else { "refused" };
                assert_eq!(recorded, expected, "{source} sealed by {hold}");
            }
        }
        admin.close().await;
        built.shutdown().await;
        Ok(())
    }
    .await;
    result
}

/// Replays `Proxiima.Authentication.systemHoldGrants` on a running engine.
/// Each `Proxiima.Authentication.SystemHold` seals a System context, the
/// borrowed witness directly and the owned [`proxiima::SystemContextSealer`]
/// in a spawned task, and the context reaches exactly what its row grants:
/// `systemWrite` is a group's Fact write; `read` is a read of the group's
/// Fact; `cite` is a Fact write that cites it (every path family:
/// `a_context_sealer_creates_new_entries_and_nothing_else`); `administer` is
/// adding a member to a group; `ownerInverse` is the
/// group's export, import and erase, a group-admin bootstrap and operator
/// maintenance; `operate` is a System unit of work, which takes the witness
/// itself; `sharedKeys` is replaying a Fact's request key and receipt and a
/// Goal's request id the witness wrote. That the sealer is no witness is held by the `compile_fail,E0308`
/// doctest on `SystemContextSealer`
/// (`Proxiima.Authentication.the_context_sealer_only_writes`).
#[tokio::test]
async fn each_system_hold_reaches_what_the_ledger_grants() -> TestResult {
    let vectors: Value =
        serde_json::from_str(include_str!("../../../core/tests/ledger_vectors.json"))?;
    let grants = hold_grants(&vectors)?;
    let split_db = clone_split_core_db("proxiima_kind_rule_system_hold").await?;
    let database = split_db.name().to_owned();
    let result: TestResult = async {
        let group_id = GroupId::new(Uuid::now_v7());
        let group = OwnerId::from(group_id);
        let built = boot(
            &database,
            group,
            Arc::new(TestEmbeddingRouter::default()),
            None,
        )
        .await?;
        let admin = PgPool::connect(&db_url(&database)).await?;
        let engine = built.host().engine();
        let administered = GroupId::new(Uuid::now_v7());
        test_fixtures::create_group(&admin, administered).await?;
        let roles = OwnerRoles::for_subject(
            UserId::new(Uuid::now_v7()),
            [
                (group, Role::admin()),
                (OwnerId::from(administered), Role::admin()),
            ],
        )?;
        // The control writes the group a Fact, to read, and exports it, for
        // the imports.
        let control = AuthzContext::for_system(built.system_authority(), roles.clone());
        let fact = engine
            .ingest_fact(
                &control,
                FactWrite::new(group, "test/system-hold", &system_note()),
            )
            .await?
            .memory_id;
        let mut stream = Vec::new();
        engine
            .export_owner(
                &control,
                OwnerExportTarget::GroupOwner { group_id },
                &mut stream,
            )
            .await?;
        for HoldGrant {
            input: [hold, power],
            out,
        } in grants
        {
            let authz = sealed_under(&built, &hold, roles.clone(), None).await?;
            let reached = match power.as_str() {
                "systemWrite" => granted(
                    engine
                        .ingest_fact(
                            &authz,
                            FactWrite::new(group, "test/system-hold", &system_note()),
                        )
                        .await
                        .map(drop),
                )?,
                "read" => reads(engine, &authz, fact).await?,
                "cite" => cites(engine, &authz, group, fact).await?,
                "sharedKeys" => shares_keys(engine, &control, &authz, group, &hold).await?,
                "administer" => administers(engine, &admin, &authz, administered).await?,
                "ownerInverse" => {
                    owner_inverse_reach(engine, &admin, &authz, group_id, &stream).await?
                }
                "operate" => match hold.as_str() {
                    "witness" => engine.system_unit_of_work(built.system_authority()).is_ok(),
                    // Refused by the type: `SystemContextSealer`'s `compile_fail,E0308`.
                    "contextSealer" => false,
                    other => return Err(format!("unknown ledger hold {other}").into()),
                },
                other => return Err(format!("unknown ledger power {other}").into()),
            };
            assert_eq!(reached, out, "{hold} {power}");
        }
        admin.close().await;
        built.shutdown().await;
        Ok(())
    }
    .await;
    result
}

/// `Proxiima.Authentication.systemHoldGrants` at `cite`, once per family of
/// write that names committed state: a Fact's references, the context's read
/// set, a Goal's motivation, dependency and local evidence, a Goal edit, a
/// derived memory's revision prior and its new series, a Fact's series
/// handle and natural key, and a forget. Each passes with the witness's context. With a
/// context sealer's at the same roles each is refused, with a refusal that
/// says so, and an absent id is refused the same way, before storage could
/// answer `NotFound`. The same sealer still writes a plain Fact and creates
/// a plain Goal: a context sealer creates new entries and nothing else.
#[tokio::test]
async fn a_context_sealer_creates_new_entries_and_nothing_else() -> TestResult {
    let split_db = clone_split_core_db("proxiima_kind_rule_system_cite").await?;
    let database = split_db.name().to_owned();
    let result: TestResult = async {
        let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
        let built = boot(
            &database,
            group,
            Arc::new(TestEmbeddingRouter::default()),
            None,
        )
        .await?;
        let engine = built.host().engine();
        let roles = OwnerRoles::for_subject(UserId::new(Uuid::now_v7()), [(group, Role::admin())])?;
        let witness = AuthzContext::for_system(built.system_authority(), roles.clone());
        let sealer = sealed_under(&built, "contextSealer", roles, None).await?;
        engine
            .ingest_fact(
                &sealer,
                FactWrite::new(group, "test/system-cite", &system_note()),
            )
            .await?;
        engine
            .create_goal(
                &sealer,
                goal(group, "sealer-plain", topology(None, None, None)?)?,
            )
            .await?;
        // The committed entries the writes name, written by the witness.
        // Each write carries a note of its own, so none replays another.
        let notes = (system_note(), system_note());
        let cited = engine
            .ingest_fact(
                &witness,
                FactWrite::new(group, "test/system-cite", &notes.0),
            )
            .await?;
        let cited_fact = cited.memory_id;
        let forgettable = engine
            .ingest_fact(
                &witness,
                FactWrite::new(group, "test/system-cite", &notes.1),
            )
            .await?
            .memory_id;
        let dependency = engine
            .create_goal(
                &witness,
                goal(group, "dependency", topology(None, None, None)?)?,
            )
            .await?
            .goal_id;
        let perspective = engine
            .derive_memory(&witness, interpretation(new_series(), group, cited_fact))
            .await?
            .memory_id;
        let committed = Named {
            fact: cited_fact,
            series: SeriesHandle::new(cited.handle),
            perspective,
            goal: dependency,
            forgettable,
        };
        let absent = MemoryId::new(Uuid::now_v7());
        let absent = Named {
            fact: absent,
            series: SeriesHandle::new(Uuid::now_v7()),
            perspective: absent,
            goal: proxiima_core::GoalId::new(Uuid::now_v7()),
            forgettable: absent,
        };
        // The sealer first, so the witness's revision and forget come last.
        for (hold, authz, named, passes) in [
            ("contextSealer", &sealer, &committed, false),
            ("absent", &sealer, &absent, false),
            ("witness", &witness, &committed, true),
        ] {
            for (family, reached) in citing_writes(engine, authz, hold, group, named).await? {
                assert_eq!(reached, passes, "{hold} {family}");
            }
        }
        built.shutdown().await;
        Ok(())
    }
    .await;
    result
}

/// The committed entries a citing write names.
struct Named {
    fact: MemoryId,
    /// The Fact's series.
    series: SeriesHandle,
    perspective: MemoryId,
    goal: proxiima_core::GoalId,
    forgettable: MemoryId,
}

/// Whether `authz` passes each family of write that names an entry of
/// `named`, by family. A refusal other than a context sealer's fails.
async fn citing_writes(
    engine: &proxiima::Engine,
    authz: &AuthzContext,
    hold: &str,
    group: OwnerId,
    named: &Named,
) -> TestResult<Vec<(&'static str, bool)>> {
    // Each write carries a note of its own, so none replays another.
    let notes = [system_note(), system_note(), system_note(), system_note()];
    let refs = FactWrite::new(group, "test/system-cite", &notes[0]).refs([named.fact]);
    let series = FactWrite::new(group, "test/system-cite", &notes[3]).handle(named.series);
    let pins = proxiima_core::ReadSet::new([proxiima_core::ReadPin::Local {
        memory: named.fact,
        space: group,
    }])?;
    let pinned = authz.clone().with_read_set(pins)?;
    let read = FactWrite::new(group, "test/system-cite", &notes[1]);
    let goals = [
        ("motivation", topology(Some(named.perspective), None, None)?),
        ("dependency", topology(None, Some(named.goal), None)?),
        ("evidence", topology(None, None, Some(named.fact))?),
    ];
    let mut reached = vec![
        ("refs", cited(engine.ingest_fact(authz, refs).await)?),
        ("read set", cited(engine.ingest_fact(&pinned, read).await)?),
    ];
    for (family, topology) in goals {
        let request = goal(group, &format!("{hold}-{family}"), topology)?;
        reached.push((family, cited(engine.create_goal(authz, request).await)?));
    }
    let edit = proxiima_core::GoalTransitionRequest {
        owner: group,
        prior_goal_id: named.goal,
        transition: proxiima_core::verbs::goal_write::GoalTransitionKind::Start,
        authorship: GoalAuthorship::User,
        request_id: IdempotencyKey::new(format!("{hold}-goal-edit"))?,
        author_self_perspective_id: None,
    };
    reached.push((
        "goal edit",
        cited(engine.transition_goal(authz, &edit).await)?,
    ));
    let revision = MemoryTarget::Revision(named.perspective);
    reached.push((
        "revision prior",
        derived(engine, authz, group, revision, &notes[2]).await?,
    ));
    let note = system_note();
    reached.push((
        "new series",
        derived(engine, authz, group, new_series(), &note).await?,
    ));
    reached.push(("series", cited(engine.ingest_fact(authz, series).await)?));
    // `AgentNoteV1` declares a natural key, by which storage may pick a series.
    let keyed_note = AgentNoteV1 {
        note_id: Uuid::now_v7(),
        title: "natural key".into(),
        body: "natural key".into(),
        tags: Vec::new(),
        idempotency_key: None,
    };
    let natural = FactWrite::new(group, "test/system-cite", &keyed_note);
    reached.push((
        "natural key",
        cited(engine.ingest_fact(authz, natural).await)?,
    ));
    let forget = engine.forget_memory(authz, group, named.forgettable).await;
    reached.push(("forget", cited(forget)?));
    Ok(reached)
}

/// Whether `authz` derives a Perspective at `target` in a unit of work that
/// writes its subject, so it names only what `target` names.
async fn derived(
    engine: &proxiima::Engine,
    authz: &AuthzContext,
    group: OwnerId,
    target: MemoryTarget,
    note: &UtteranceV1,
) -> TestResult<bool> {
    let mut unit = engine.unit_of_work(authz).await?;
    let subject = unit
        .ingest_fact(FactWrite::new(group, "test/system-cite", note))
        .await?
        .memory_id;
    let derived = cited(
        unit.derive_memory(interpretation(target, group, subject))
            .await,
    )?;
    if derived {
        unit.commit().await?;
    }
    Ok(derived)
}

/// A Fact of `note` under the request key `key`, fingerprinted by the note.
fn keyed<'a>(
    group: OwnerId,
    note: &'a UtteranceV1,
    key: &str,
) -> TestResult<FactWrite<'a, UtteranceV1>> {
    let fingerprint = ContentFingerprint::builder(KeyScope::Note)
        .text("note", &note.text)
        .build();
    let request = RequestKey::new(KeyScope::Note, IdempotencyKey::new(key)?, fingerprint);
    Ok(FactWrite::new(group, "test/system-keys", note).request_key(request))
}

/// `Proxiima.Authentication.systemHoldGrants` at `sharedKeys`, the other
/// way: no other writer claims a context sealer's derived key beforehand.
/// The sealer's Goal request id and Fact receipt key for one owner are read
/// back from storage. In another owner the witness cannot name the Goal id
/// (its spring refuses the shape) and is refused the receipt key, and the
/// sealer's own create and Fact there then land fresh.
#[tokio::test]
async fn no_writer_claims_a_context_sealers_key_beforehand() -> TestResult {
    let split_db = clone_split_core_db("proxiima_kind_rule_sealer_keys").await?;
    let database = split_db.name().to_owned();
    let result: TestResult = async {
        let first = OwnerId::from(GroupId::new(Uuid::now_v7()));
        let second = OwnerId::from(GroupId::new(Uuid::now_v7()));
        let built = boot(
            &database,
            first,
            Arc::new(TestEmbeddingRouter::default()),
            None,
        )
        .await?;
        let admin = PgPool::connect(&db_url(&database)).await?;
        test_fixtures::create_group(&admin, second.as_group()).await?;
        let engine = built.host().engine();
        let subject = UserId::new(Uuid::now_v7());
        let roles =
            OwnerRoles::for_subject(subject, [(first, Role::admin()), (second, Role::admin())])?;
        let sealer = sealed_under(&built, "contextSealer", roles, None).await?;
        let note = system_note();

        let goal_first = engine
            .create_goal(&sealer, goal(first, "k1", topology(None, None, None)?)?)
            .await?;
        let fact_first = engine
            .ingest_fact(&sealer, FactWrite::new(first, "test/system-keys", &note))
            .await?;
        let derived_goal: String =
            sqlx::query_scalar("SELECT request_id FROM proxiima_core.goal WHERE t=$1")
                .bind(goal_first.goal_id.into_inner())
                .fetch_one(&admin)
                .await?;
        let derived_receipt: String =
            sqlx::query_scalar("SELECT ingest_key FROM proxiima_core.memory WHERE t=$1")
                .bind(fact_first.memory_id.into_inner())
                .fetch_one(&admin)
                .await?;

        // Narrowed to the second owner, so the draft's owner resolves.
        let witness = AuthzContext::for_system(
            built.system_authority(),
            OwnerRoles::for_subject(subject, [(second, Role::admin())])?,
        )
        .narrowed_to_owner(second)
        .ok_or("the witness writes the second owner")?;
        let claimed = IdempotencyKey::new(derived_goal.as_str());
        assert!(
            claimed.is_err(),
            "the Goal id spring refuses {derived_goal}"
        );
        let mut draft = proxiima::spiice::FactWriteCommand::from_payload("test/system-keys", &note);
        draft.ingest_key = Some(derived_receipt.clone());
        let refused = engine
            .authorize_fact_ingest(&witness, draft, &[SidecarPayload::fact(note.clone())])
            .await
            .map(drop)
            .expect_err("the receipt key is the sealer's");
        assert_eq!(refused.code, ErrorCode::InvalidArgument, "{refused:?}");
        assert!(
            refused
                .message
                .contains("ingest_key must not start with `sealer:`"),
            "{refused:?}"
        );

        let goal_second = engine
            .create_goal(&sealer, goal(second, "k1", topology(None, None, None)?)?)
            .await?;
        assert!(!goal_second.idempotent_replay);
        assert_ne!(goal_second.goal_id, goal_first.goal_id);
        let fact_second = engine
            .ingest_fact(&sealer, FactWrite::new(second, "test/system-keys", &note))
            .await?;
        assert!(!fact_second.idempotent_replay);
        assert_ne!(fact_second.memory_id, fact_first.memory_id);
        admin.close().await;
        built.shutdown().await;
        Ok(())
    }
    .await;
    result
}

/// Whether `authz`'s keyed writes replay what `control` wrote under the same
/// keys (`Proxiima.Authentication.systemHoldGrants` at `sharedKeys`): a
/// Fact's request key and receipt, and a Goal's request id. A write that does
/// not lands fresh and names none of `control`'s entries, not even through a
/// conflict, and its own retry replays it.
async fn shares_keys(
    engine: &proxiima::Engine,
    control: &AuthzContext,
    authz: &AuthzContext,
    group: OwnerId,
    hold: &str,
) -> TestResult<bool> {
    let note = system_note();
    let key = format!("{hold}-shared-fact");
    let theirs = engine
        .ingest_fact(control, keyed(group, &note, &key)?)
        .await?;
    let mine = engine
        .ingest_fact(authz, keyed(group, &note, &key)?)
        .await?;
    let goal_key = format!("{hold}-shared-goal");
    let plain = || goal(group, &goal_key, topology(None, None, None)?);
    let their_goal = engine.create_goal(control, plain()?).await?;
    let my_goal = engine.create_goal(authz, plain()?).await?;
    let shared = mine.memory_id == theirs.memory_id;
    assert_eq!(shared, my_goal.goal_id == their_goal.goal_id, "{hold}");
    if shared {
        return Ok(true);
    }
    let again = engine
        .ingest_fact(authz, keyed(group, &note, &key)?)
        .await?;
    assert_eq!(
        again.memory_id, mine.memory_id,
        "{hold} replays its own Fact"
    );
    let goal_again = engine.create_goal(authz, plain()?).await?;
    assert_eq!(
        goal_again.goal_id, my_goal.goal_id,
        "{hold} replays its own Goal"
    );
    // A key `control` wrote with other content: a conflict, were it shared.
    let conflict = format!("{hold}-conflict");
    engine
        .ingest_fact(control, keyed(group, &system_note(), &conflict)?)
        .await?;
    let fresh = engine
        .ingest_fact(authz, keyed(group, &system_note(), &conflict)?)
        .await?;
    assert!(!fresh.idempotent_replay, "{hold} lands fresh");
    Ok(false)
}

/// Whether a write that names a committed entry passed. Its only accepted
/// refusal is a context sealer's (`Proxiima.Authentication.systemHoldGrants`
/// at `cite`).
fn cited<T>(result: Result<T, ProtocolError>) -> TestResult<bool> {
    match result {
        Ok(_) => Ok(true),
        Err(error)
            if error.code == ErrorCode::Forbidden
                && error.message.starts_with(
                    "a SystemContextSealer's context reads nothing, so its write cites no committed entry",
                ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error.to_string().into()),
    }
}

fn new_series() -> MemoryTarget {
    MemoryTarget::Series(SeriesHandle::new(Uuid::now_v7()))
}

/// A Perspective on the Fact `subject`.
fn interpretation(target: MemoryTarget, owner: OwnerId, subject: MemoryId) -> DerivedMemory {
    DerivedMemory::interpretation(
        target,
        owner,
        "system cite",
        InterpretationV1::fixture("system cite", 90, [(subject, MemoryKind::Fact)]),
    )
}

/// A Goal topology that names the Perspective, the Goal and the Fact given.
fn topology(
    motivation: Option<MemoryId>,
    dependency: Option<proxiima_core::GoalId>,
    evidence: Option<MemoryId>,
) -> TestResult<GoalTopologyWrite> {
    Ok(GoalTopologyWrite::new(
        motivation
            .map(GoalMotivationRef::perspective)
            .into_iter()
            .collect(),
        dependency
            .map(proxiima_core::GoalDependencyRef::new)
            .into_iter()
            .collect(),
        evidence.map(GoalEvidenceRef::new).into_iter().collect(),
    )?)
}

/// A Goal for `owner` with `topology`.
fn goal(
    owner: OwnerId,
    key: &str,
    topology: GoalTopologyWrite,
) -> TestResult<GoalCreateRequest<SimpleTextGoalV1>> {
    Ok(GoalCreateRequest {
        owner,
        topology,
        title: key.into(),
        text: key.into(),
        payload: SimpleTextGoalV1 {},
        request_id: IdempotencyKey::new(key)?,
        authorship: GoalAuthorship::User,
        author_self_perspective_id: None,
    })
}

/// A `Proxiima.Authentication.systemHoldGrants` row, as the vectors carry it.
#[derive(serde::Deserialize)]
struct HoldGrant {
    #[serde(rename = "in")]
    input: [String; 2],
    out: bool,
}

fn hold_grants(vectors: &Value) -> TestResult<Vec<HoldGrant>> {
    let grants: Vec<HoldGrant> =
        serde_json::from_value(vectors["Proxiima.Authentication.systemHoldGrants"].clone())?;
    assert_eq!(grants.len(), 14);
    Ok(grants)
}

/// A System context sealed under the `Proxiima.Authentication.SystemHold`
/// `hold`, with `writer` when the host gives one. The owned sealer seals in
/// a spawned task, where a borrow of the witness cannot go.
async fn sealed_under(
    built: &BuiltProxiima,
    hold: &str,
    roles: OwnerRoles,
    writer: Option<WriterAttribution>,
) -> TestResult<AuthzContext> {
    match hold {
        "witness" => Ok(match writer {
            Some(writer) => {
                AuthzContext::for_system_with_writer(built.system_authority(), roles, writer)
            }
            None => AuthzContext::for_system(built.system_authority(), roles),
        }),
        "contextSealer" => {
            let sealer = built.system_context_sealer();
            Ok(tokio::spawn(async move {
                match writer {
                    Some(writer) => sealer.for_system_with_writer(roles, writer),
                    None => sealer.for_system(roles),
                }
            })
            .await?)
        }
        other => Err(format!("unknown ledger hold {other}").into()),
    }
}

/// A Fact of its own, so none replays another. Its schema declares no
/// natural key, so a context sealer's write of it names no series.
fn system_note() -> UtteranceV1 {
    UtteranceV1 {
        speaker: Speaker::Agent,
        conversation_id: "system writer".into(),
        text: Uuid::now_v7().to_string(),
    }
}

/// Whether an engine call was granted: `Forbidden` is a refusal, and any
/// other error fails the replay.
fn granted(result: Result<(), ProtocolError>) -> TestResult<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(error) if error.code == ErrorCode::Forbidden => Ok(false),
        Err(error) => Err(error.to_string().into()),
    }
}

/// Whether `authz` reads the Fact `fact`.
async fn reads(
    engine: &proxiima::Engine,
    authz: &AuthzContext,
    fact: MemoryId,
) -> TestResult<bool> {
    granted(
        engine
            .get_memory(
                authz,
                &GetMemoryReadRequest {
                    memory_id: fact,
                    neighbor_edges: proxiima::NeighborEdges::Structural,
                    at: proxiima::host::ReadAt::Version,
                },
            )
            .await
            .map(drop),
    )
}

/// Whether `authz` writes a Fact that cites the Fact `fact`.
async fn cites(
    engine: &proxiima::Engine,
    authz: &AuthzContext,
    group: OwnerId,
    fact: MemoryId,
) -> TestResult<bool> {
    granted(
        engine
            .ingest_fact(
                authz,
                FactWrite::new(group, "test/system-hold", &system_note()).refs([fact]),
            )
            .await
            .map(drop),
    )
}

/// Whether `authz` adds a fresh user to `group` as a viewer.
async fn administers(
    engine: &proxiima::Engine,
    admin: &PgPool,
    authz: &AuthzContext,
    group: GroupId,
) -> TestResult<bool> {
    let member = UserId::new(Uuid::now_v7());
    test_fixtures::create_user(admin, member).await?;
    granted(
        engine
            .add_member(
                authz,
                group,
                OwnerId::from(member),
                proxiima_core::Relation::Viewer,
            )
            .await,
    )
}

/// Whether `authz` is admitted to the owner-inverse lanes: the group's
/// export, import and erase, a group-admin bootstrap and operator
/// maintenance. Every lane must answer alike. The erase and the bootstrap
/// take a fresh group each.
async fn owner_inverse_reach(
    engine: &proxiima::Engine,
    admin: &PgPool,
    authz: &AuthzContext,
    group_id: GroupId,
    stream: &[u8],
) -> TestResult<bool> {
    let mut sink = Vec::new();
    let export = granted(
        engine
            .export_owner(authz, OwnerExportTarget::GroupOwner { group_id }, &mut sink)
            .await
            .map(drop),
    )?;
    let import = !matches!(
        engine.import_owner(authz, &mut &*stream).await,
        Err(OwnerImportError::Admission(ref error)) if error.code == ErrorCode::Forbidden
    );
    let doomed = GroupId::new(Uuid::now_v7());
    test_fixtures::create_group(admin, doomed).await?;
    let erase = !matches!(
        engine.erase_group_owner(authz, doomed).await?,
        OwnerEraseOutcome::Unauthorized { .. }
    );
    let fresh = GroupId::new(Uuid::now_v7());
    let first_admin = UserId::new(Uuid::now_v7());
    test_fixtures::create_group(admin, fresh).await?;
    test_fixtures::create_user(admin, first_admin).await?;
    let bootstrap = granted(
        engine
            .bootstrap_group_admin(authz, fresh, first_admin)
            .await,
    )?;
    let maintenance = granted(engine.sweep_orphan_embedding_rows(authz).await.map(drop))?;
    let lanes = [export, import, erase, bootstrap, maintenance];
    if lanes.iter().all(|lane| *lane == export) {
        Ok(export)
    } else {
        Err(format!("export, import, erase, bootstrap, maintenance answered {lanes:?}").into())
    }
}

/// Write a Fact as `authz` and name the stored row's writer as a
/// `Proxiima.Authentication.SystemWriteRecord`.
async fn recorded_writer(
    engine: &proxiima::Engine,
    admin: &PgPool,
    group: OwnerId,
    authz: &AuthzContext,
    subject: UserId,
    attested: WriterAttribution,
) -> TestResult<&'static str> {
    let written = match engine
        .ingest_fact(
            authz,
            FactWrite::new(group, "test/system-writer", &system_note()),
        )
        .await
    {
        Ok(written) => written,
        Err(error) if error.code == ErrorCode::Forbidden => return Ok("refused"),
        Err(error) => return Err(error.to_string().into()),
    };
    let (by, via): (Uuid, Option<Uuid>) =
        sqlx::query_as("SELECT \"by\", via FROM proxiima_core.memory WHERE t = $1")
            .bind(written.memory_id.into_inner())
            .fetch_one(admin)
            .await?;
    let writer = WriterAttribution { by, via };
    if writer == attested {
        Ok("attestedWriter")
    } else if writer
        == (WriterAttribution {
            by: subject.into_inner(),
            via: None,
        })
    {
        Ok("subject")
    } else {
        Err(format!("recorded {writer:?}").into())
    }
}

/// What decides a `proxiima_core` row's kind. Every base table is listed; the
/// census refuses one that is not.
#[derive(Clone, Copy, Debug)]
enum Rows {
    /// Its own `kind` column.
    Kind,
    /// Every row belongs to a Goal.
    Goal,
    /// Goal collaboration rows are readable in the Goal floor but writes go
    /// through the platform command gateway (or the projection trigger).
    GoalPlatformOnly,
    /// The memory at this column.
    Memory(&'static str),
    /// A Fact schema's sidecar: the memory at `t`, only ever a Fact.
    FactSidecar,
    /// The admission naming it, live or forgotten.
    Content,
    /// Its `memory_head`.
    ClosedHandle,
    /// Fact-only, owner-level or ownerless: no A/P/G row exists.
    NoKind,
}

const TABLES: &[(&str, Rows)] = &[
    ("agent_derivation_v1", Rows::Memory("t")),
    ("agent_note_v1", Rows::FactSidecar),
    ("blob", Rows::NoKind),
    ("blob_uploads", Rows::NoKind),
    ("closed_handle", Rows::ClosedHandle),
    ("cold_purge_pending", Rows::NoKind),
    ("content", Rows::Content),
    ("decision_v1", Rows::FactSidecar),
    ("decision_statement", Rows::FactSidecar),
    ("decision_sentence", Rows::NoKind),
    ("decision_sentence_original", Rows::NoKind),
    ("delegated_authority_grants", Rows::NoKind),
    ("embedding_catch_ups", Rows::NoKind),
    ("embedding_heads", Rows::Memory("entity_id")),
    ("embedding_jobs", Rows::Memory("entity_id")),
    ("embedding_route_revisions", Rows::NoKind),
    ("holder_cap", Rows::NoKind),
    ("space_cap", Rows::NoKind),
    ("group_account", Rows::NoKind),
    ("holder_count", Rows::NoKind),
    ("holder_space_count", Rows::NoKind),
    ("holder_series", Rows::NoKind),
    ("holder_blob", Rows::NoKind),
    ("removed_owners", Rows::NoKind),
    ("embeddings", Rows::Memory("entity_id")),
    ("erased_conversation", Rows::NoKind),
    ("erased_pin_target", Rows::NoKind),
    ("erased_utterance_key", Rows::NoKind),
    ("export_erase_fence", Rows::NoKind),
    ("spiice_surface", Rows::NoKind),
    ("goal", Rows::Goal),
    ("goal_change_v1", Rows::FactSidecar),
    ("goal_head", Rows::Goal),
    ("goal_access_grant", Rows::GoalPlatformOnly),
    ("goal_memory_publication", Rows::GoalPlatformOnly),
    ("goal_motivation_index", Rows::GoalPlatformOnly),
    ("goal_projection", Rows::GoalPlatformOnly),
    ("goal_replay_declaration", Rows::Goal),
    ("goal_work_binding", Rows::GoalPlatformOnly),
    ("group_edges", Rows::NoKind),
    ("group_lock_request", Rows::NoKind),
    ("group_memberships", Rows::NoKind),
    ("group_role_projection", Rows::NoKind),
    ("ingest_keys", Rows::NoKind),
    ("installation", Rows::NoKind),
    ("interpretation_v1", Rows::Memory("t")),
    ("lexical_default", Rows::NoKind),
    ("lexical_languages", Rows::NoKind),
    ("maintenance_lease", Rows::NoKind),
    ("vector_index_unsent_intents", Rows::NoKind),
    ("search_continuation_plans", Rows::NoKind),
    ("memory", Rows::Kind),
    ("memory_external_origin", Rows::Memory("t")),
    ("memory_head", Rows::Kind),
    ("memory_owner_move_count", Rows::NoKind),
    ("owner_follows", Rows::NoKind),
    ("owner_rls_installed", Rows::NoKind),
    ("owner_rls_table", Rows::NoKind),
    ("owner_rls_epoch", Rows::NoKind),
    ("owners", Rows::NoKind),
    ("projection", Rows::Memory("memory_id")),
    ("publication_backlog", Rows::NoKind),
    ("publication_consumer", Rows::NoKind),
    ("publication_counter", Rows::NoKind),
    ("publication_delivery", Rows::NoKind),
    ("publication_origin", Rows::NoKind),
    ("publication_outbox", Rows::NoKind),
    ("retention", Rows::NoKind),
    ("schema_evolution", Rows::NoKind),
    ("schema_evolution_authority", Rows::NoKind),
    ("schema_evolution_publication", Rows::NoKind),
    ("sketch", Rows::Kind),
    ("source_cursors", Rows::NoKind),
    ("store_identity", Rows::NoKind),
    ("task_goal_v1", Rows::Goal),
    ("upload_v1", Rows::FactSidecar),
    ("utterance_v1", Rows::FactSidecar),
    ("vector_index_debt", Rows::Memory("entity_id")),
    ("write_act_v1", Rows::FactSidecar),
];

/// Rows of an Abstraction, Perspective or Goal, as the superuser sees them.
fn above_fact(table: &'static str, rows: Rows) -> Option<SqlText> {
    const ABOVE_FACT_END: &str = " AND m.kind <> 'fact')";
    let mut sql = SqlText::new("SELECT to_jsonb(x)::text FROM proxiima_core.");
    sql.push_ident(&table_ident(table)).push(" AS x WHERE ");
    match rows {
        Rows::Kind => {
            sql.push("x.kind::text <> 'fact'");
        }
        Rows::Goal | Rows::GoalPlatformOnly => {
            sql.push("true");
        }
        Rows::Memory(column) => {
            sql.push("EXISTS (SELECT 1 FROM proxiima_core.memory AS m WHERE m.t = x.")
                .push_ident(&PgIdent::column(column).expect("a TABLES column"))
                .push(ABOVE_FACT_END);
        }
        Rows::Content => {
            sql.push(
                "EXISTS (SELECT 1 FROM proxiima_core.memory AS m WHERE m.content_id = x.content_id",
            )
            .push(ABOVE_FACT_END);
        }
        Rows::ClosedHandle => {
            sql.push(
                "EXISTS (SELECT 1 FROM proxiima_core.memory_head AS h
                                WHERE h.handle = x.handle AND h.kind <> 'fact')",
            );
        }
        Rows::FactSidecar | Rows::NoKind => return None,
    }
    Some(sql)
}

fn table_ident(table: &str) -> PgIdent {
    PgIdent::name(table).expect("a TABLES entry is a plain table name")
}

/// One statement over one row, the row bound as `$1` (its `to_jsonb` text).
async fn run_on_row(
    connection: &mut sqlx::PgConnection,
    statement: SqlText,
    row: &str,
) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error> {
    sqlx::query(statement).bind(row).execute(connection).await
}

fn sqlstate(error: &sqlx::Error) -> Option<String> {
    error
        .as_database_error()
        .and_then(|db| db.code().map(std::borrow::Cow::into_owned))
}

/// Direct SQL as the runtime role with a Fact-only scope (`Role::ingest()`):
/// no owner-keyed table returns an Abstraction, Perspective or Goal row, and
/// none lets one be written.
#[expect(clippy::too_many_lines, reason = "one scope, every table")]
async fn assert_fact_scope_sql(
    database: &str,
    admin: &PgPool,
    group: OwnerId,
    seeded: &Seeded,
) -> TestResult {
    let goal_handle: Uuid = sqlx::query_scalar(
        "SELECT handle FROM proxiima_core.goal_head WHERE owner_id = $1 LIMIT 1",
    )
    .bind(group.into_inner())
    .fetch_one(admin)
    .await?;
    let fact_t = handle_id(&seeded.fact)?;
    let perspective_t = handle_id(&seeded.perspective)?;
    let perspective_handle: Uuid =
        sqlx::query_scalar("SELECT handle FROM proxiima_core.memory_head WHERE t = $1")
            .bind(perspective_t)
            .fetch_one(admin)
            .await?;
    // Raw INSERT on purpose: a census row in each goal collaboration table
    // naming the group as subject and actor, which the person-driven
    // collaboration commands do not write.
    test_fixtures::insert_goal_grant(
        admin,
        goal_handle,
        group.into_inner(),
        group.into_inner(),
        Role::ingest().with_goals(GoalAccess::Reads),
    )
    .await?;
    sqlx::query(
        "INSERT INTO proxiima_core.goal_memory_publication
            (goal_handle, memory_t, source_owner, source_generation,
             controller_generation, permitted_use, published_by)
         VALUES ($1, $2, $3, 0, 0, 'read', $3)",
    )
    .bind(goal_handle)
    .bind(fact_t)
    .bind(group.into_inner())
    .execute(admin)
    .await?;
    sqlx::query(
        "INSERT INTO proxiima_core.goal_work_binding
            (goal_handle, memory_handle, source_owner, source_generation,
             controller_generation, bound_by)
         VALUES ($1, $2, $3, 0, 0, $3)",
    )
    .bind(goal_handle)
    .bind(perspective_handle)
    .bind(group.into_inner())
    .execute(admin)
    .await?;
    let census: Vec<String> = sqlx::query_scalar(
        "SELECT c.relname::text FROM pg_class AS c
           JOIN pg_namespace AS n ON n.oid = c.relnamespace
          WHERE n.nspname = 'proxiima_core' AND c.relkind IN ('r', 'p')
          ORDER BY 1",
    )
    .fetch_all(admin)
    .await?;
    let mut listed: Vec<String> = TABLES
        .iter()
        .map(|(table, _)| (*table).to_owned())
        .collect();
    listed.sort_unstable();
    assert_eq!(census, listed, "every proxiima_core table has a row kind");

    // Rows the seeding cannot reach through a verb without S3.
    let abstraction = handle_id(&seeded.abstraction)?;
    // Raw INSERT: only a schema evolution closes a handle, inline in its step
    // (`preserve_closed_series`); no function writes the row alone.
    sqlx::query(
        "INSERT INTO proxiima_core.closed_handle (handle)
         SELECT handle FROM proxiima_core.memory WHERE t = $1",
    )
    .bind(handle_id(&seeded.unpinned)?)
    .execute(admin)
    .await?;
    // Forget the unpinned Abstraction the way forget does: the row stays,
    // marked, with its sidecar.
    sqlx::query("UPDATE proxiima_core.memory SET forgotten_at = now() WHERE t = $1")
        .bind(handle_id(&seeded.unpinned)?)
        .execute(admin)
        .await?;
    // An other-store origin of the Abstraction: the row reads and
    // writes at its memory's kind.
    test_fixtures::create_external_origin(
        admin,
        MemoryId::new(abstraction),
        proxiima_core::new_memory_uuid(5),
    )
    .await?;
    // Raw INSERT on purpose: a permanently failed job, a state a fresh enqueue never writes.
    sqlx::query(
        "INSERT INTO proxiima_core.embedding_jobs (entity_id, model_id, owner_id, status, dim)
         VALUES ($1, 'test-embed', $2, 'failed_permanent', 1024)",
    )
    .bind(abstraction)
    .bind(group.into_inner())
    .execute(admin)
    .await?;

    let (runtime_url, _) = split_role_urls(database).await?;
    let runtime = PgPool::connect(&runtime_url).await?;
    let ingest = context(group, Role::ingest());
    let scope = ingest.owner_scope().ok_or("authenticated scope")?;
    let admin_context = context(group, Role::admin());
    let full_scope = admin_context.owner_scope().ok_or("authenticated scope")?;

    // Group topology and its folded projection are owner-control metadata.
    // They must be visible to the managed group endpoint where policy allows,
    // while a Fact-only scope cannot forge either endpoint or projection row.
    let extra_group = Uuid::now_v7();
    test_fixtures::create_group(admin, GroupId::new(extra_group)).await?;
    let mut topology = proxiima_storage_pg::begin_owner_transaction(&runtime, scope).await?;
    // Raw INSERT on purpose: the runtime role under a Fact-only scope must be refused.
    let edge = sqlx::query(
        "INSERT INTO proxiima_core.group_edges
            (child_group_id, parent_group_id, relation)
         VALUES ($1, $2, 'viewer')",
    )
    .bind(extra_group)
    .bind(group.into_inner())
    .execute(&mut *topology)
    .await;
    assert!(
        edge.is_err(),
        "Fact-only scope must not write group topology"
    );
    topology.rollback().await?;
    let mut topology = proxiima_storage_pg::begin_owner_transaction(&runtime, scope).await?;
    // Raw INSERT on purpose: the runtime role under a Fact-only scope must be refused.
    let projection = sqlx::query(
        "INSERT INTO proxiima_core.group_role_projection
            (member_user_id, group_id, read_ceiling, write_ceiling, goal_access, administers, manage)
         VALUES ($1, $2, 'fact', 'none', 'none', false, false)",
    )
    .bind(Uuid::now_v7())
    .bind(group.into_inner())
    .execute(&mut *topology)
    .await;
    assert!(
        projection.is_err(),
        "Fact-only scope must not write the folded projection"
    );
    topology.rollback().await?;
    let mut topology = proxiima_storage_pg::begin_owner_transaction(&runtime, scope).await?;
    // Raw INSERT on purpose: the runtime role under a Fact-only scope must be refused.
    let gateway = sqlx::query(
        "INSERT INTO proxiima_core.group_lock_request (request_id, left_group_id)
         VALUES ($1, $2)",
    )
    .bind(Uuid::now_v7())
    .bind(group.into_inner())
    .execute(&mut *topology)
    .await;
    assert!(
        gateway.is_err(),
        "Fact-only scope must not forge a lock request"
    );
    topology.rollback().await?;

    // Index debt, held for the census: a drain pass skips a row it cannot
    // lock, and the Fact scope's probes never see one to wait on. Insert
    // and snapshot in one open transaction so a live embedding worker cannot
    // `FOR UPDATE SKIP LOCKED` the rows before the census reads them.
    let mut debt = admin.begin().await?;
    for (_, t) in seeded.ids()? {
        // Raw INSERT on purpose: the debt must sit uncommitted in this open transaction;
        // production writes it from triggers on `embedding_heads`.
        sqlx::query(
            "INSERT INTO proxiima_core.vector_index_debt (entity_id, model_id, dim, owner_id, op)
             VALUES ($1, 'stale-embed', 1024, $2, 'delete')",
        )
        .bind(t)
        .bind(group.into_inner())
        .execute(&mut *debt)
        .await?;
    }
    sqlx::query("SELECT 1 FROM proxiima_core.vector_index_debt FOR UPDATE")
        .execute(&mut *debt)
        .await?;
    let mut uncovered = Vec::new();
    let mut unprobed = Vec::new();
    for (table, rows) in TABLES {
        let Some(query) = above_fact(table, *rows) else {
            continue;
        };
        // The open debt transaction sees its own uncommitted rows; every other
        // table is already committed and visible here under READ COMMITTED.
        let above: Vec<String> = sqlx::query_scalar(query).fetch_all(&mut *debt).await?;
        if above.is_empty() {
            uncovered.push(*table);
            continue;
        }
        // Writable columns, in order; the first one is the UPDATE target.
        let columns: Vec<String> = sqlx::query_scalar(
            "SELECT attname::text FROM pg_attribute
              WHERE attrelid = format('proxiima_core.%I', $1::text)::regclass
                AND attnum > 0 AND NOT attisdropped AND attgenerated = ''
              ORDER BY attnum",
        )
        .bind(table)
        .fetch_all(admin)
        .await?;
        let columns = columns
            .iter()
            .map(|name| PgIdent::quoted(name))
            .collect::<Result<Vec<_>, _>>()?;
        let column = columns.first().ok_or("a writable column")?;
        let mut column_list = SqlText::new("");
        for (position, name) in columns.iter().enumerate() {
            if position > 0 {
                column_list.push(", ");
            }
            column_list.push_ident(name);
        }
        let table_name = table_ident(table);

        let mut tx = proxiima_storage_pg::begin_owner_transaction(&runtime, scope).await?;
        let mut select_all = SqlText::new("SELECT to_jsonb(x)::text FROM proxiima_core.");
        select_all.push_ident(&table_name).push(" AS x");
        let visible: BTreeSet<String> = sqlx::query_scalar(select_all)
            .fetch_all(&mut *tx)
            .await?
            .into_iter()
            .collect();
        for row in &above {
            if !matches!(rows, Rows::GoalPlatformOnly) {
                assert!(!visible.contains(row), "{table} shows a Fact scope {row}");
            }
        }
        for row in &above {
            let mut probe = tx.begin().await?;
            let mut delete = SqlText::new("DELETE FROM proxiima_core.");
            delete
                .push_ident(&table_name)
                .push(" AS x WHERE to_jsonb(x)::text = $1");
            let deleted = run_on_row(&mut probe, delete, row).await?;
            assert_eq!(
                deleted.rows_affected(),
                0,
                "{table}: a Fact scope deletes {row}"
            );
            probe.rollback().await?;
            let mut probe = tx.begin().await?;
            let mut update = SqlText::new("UPDATE proxiima_core.");
            update
                .push_ident(&table_name)
                .push(" AS x SET ")
                .push_ident(column)
                .push(" = x.")
                .push_ident(column)
                .push(
                    "
                      WHERE to_jsonb(x)::text = $1",
                );
            let updated = run_on_row(&mut probe, update, row).await?;
            assert_eq!(
                updated.rows_affected(),
                0,
                "{table}: a Fact scope updates {row}"
            );
            probe.rollback().await?;
        }
        // Content is written before the admission that names it; its kind is
        // the admission's, which the memory policy refuses.
        let inserts = if matches!(rows, Rows::Content) {
            Vec::new()
        } else {
            above.clone()
        };
        if *table == "vector_index_debt" {
            // Copies of these rows must see the committed unique key, not wait
            // on this transaction. The census already snapshotted the JSON.
            debt.commit().await?;
            debt = admin.begin().await?;
            sqlx::query("SELECT 1 FROM proxiima_core.vector_index_debt FOR UPDATE")
                .execute(&mut *debt)
                .await?;
        }
        let mut probed = 0;
        for row in &inserts {
            // A scope that writes every kind is stopped at most by the
            // duplicate; the Fact scope is refused before that, by the write
            // policy or by a BEFORE trigger that cannot see the parent row
            // either.
            // Raw INSERT on purpose: replays each table's stored row as the runtime role
            // to see whether owner RLS admits it.
            let mut insert = SqlText::new("INSERT INTO proxiima_core.");
            insert
                .push_ident(&table_name)
                .push(" (")
                .push_text(&column_list)
                .push(
                    ")
                 SELECT ",
                )
                .push_text(&column_list)
                .push(" FROM jsonb_populate_record(NULL::proxiima_core.")
                .push_ident(&table_name)
                .push(", $1::jsonb)");
            let mut full =
                proxiima_storage_pg::begin_owner_transaction(&runtime, full_scope).await?;
            let written = run_on_row(&mut full, insert.clone(), row).await;
            full.rollback().await?;
            if matches!(rows, Rows::GoalPlatformOnly) {
                assert!(
                    written.is_err(),
                    "{table}: owner DML bypassed the command gateway"
                );
                let mut probe = tx.begin().await?;
                let refused = run_on_row(&mut probe, insert, row)
                    .await
                    .expect_err("a Fact scope writes no platform-only Goal row");
                probe.rollback().await?;
                assert_ne!(
                    sqlstate(&refused).as_deref(),
                    Some("23505"),
                    "{table}: {refused}"
                );
                assert!(sqlstate(&refused).is_some(), "{table}: {refused}");
                probed += 1;
                continue;
            }
            match written {
                Ok(_) => {}
                Err(error) if sqlstate(&error).as_deref() == Some("23505") => {}
                // Not insertable as a copy at all (a closed handle, say).
                Err(_) => continue,
            }
            let mut probe = tx.begin().await?;
            let refused = run_on_row(&mut probe, insert, row)
                .await
                .expect_err("a Fact scope writes no A/P/G row");
            probe.rollback().await?;
            assert_ne!(
                sqlstate(&refused).as_deref(),
                Some("23505"),
                "{table}: {refused}"
            );
            assert!(sqlstate(&refused).is_some(), "{table}: {refused}");
            probed += 1;
        }
        if !matches!(rows, Rows::Content) && probed == 0 {
            unprobed.push(*table);
        }
        tx.rollback().await?;
    }
    debt.rollback().await?;
    runtime.close().await;
    assert!(
        uncovered.is_empty(),
        "the fixture writes no A/P/G row into {uncovered:?}"
    );
    assert!(
        unprobed.is_empty(),
        "no A/P/G row of {unprobed:?} was probed"
    );
    Ok(())
}

/// A Goal is embeddable, so the embedding tables hold Goal rows too: a
/// Perspective limit reads and deletes a Memory's rows there, not a Goal's.
#[tokio::test]
async fn an_embedding_row_of_a_goal_needs_the_goal_limit() -> TestResult {
    let split_db = clone_split_core_db("proxiima_kind_rule_goal_vec").await?;
    let database = split_db.name().to_owned();
    let result: TestResult = async {
        let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
        let built = boot(&database, group, Arc::default(), None).await?;
        let admin = PgPool::connect(&db_url(&database)).await?;
        let seeded = seed(&built.host().core_mcp_tools(), &admin, group).await?;
        let owner_id = group.into_inner();
        let goal: Uuid =
            sqlx::query_scalar("SELECT t FROM proxiima_core.goal WHERE owner_id = $1 LIMIT 1")
                .bind(owner_id)
                .fetch_one(&admin)
                .await?;
        let fact = handle_id(&seeded.fact)?;
        for (entity, target) in [
            (fact, proxiima_core::EmbeddableEntityRef::Memory {
                kind: proxiima_core::MemoryKind::Fact,
                memory_id: MemoryId::new(fact),
            }),
            (goal, proxiima_core::EmbeddableEntityRef::Goal(proxiima_core::GoalId::new(goal))),
        ] {
            test_fixtures::create_embedding_of(
                &admin,
                group,
                target,
                "goal-probe",
                vec![vec![0.5_f32; 1024]],
            )
            .await?;
            // Raw INSERT on purpose: a permanently failed job, a state a fresh enqueue never writes.
            sqlx::query(
                "INSERT INTO proxiima_core.embedding_jobs (entity_id, model_id, owner_id, status, dim)
                 VALUES ($1, 'goal-probe', $2, 'failed_permanent', 1024)",
            )
            .bind(entity)
            .bind(owner_id)
            .execute(&admin)
            .await?;
        }

        let (runtime_url, _) = split_role_urls(&database).await?;
        let runtime = PgPool::connect(&runtime_url).await?;
        let perspective =
            Role::new(AccessCeiling::Perspective, AccessCeiling::Perspective).expect("role");
        for (name, role, expected) in [
            ("new(P,P)", perspective, BTreeSet::from([fact])),
            ("viewer", Role::viewer(), BTreeSet::from([fact, goal])),
        ] {
            let authz = context(group, role);
            let scope = authz.owner_scope().ok_or("authenticated scope")?;
            let mut tx = proxiima_storage_pg::begin_owner_transaction(&runtime, scope).await?;
            let visible: BTreeSet<(String, Uuid)> = sqlx::query_as(
                "SELECT 'embeddings', entity_id FROM proxiima_core.embeddings
                  WHERE model_id = 'goal-probe'
                 UNION ALL
                 SELECT 'embedding_heads', entity_id FROM proxiima_core.embedding_heads
                  WHERE model_id = 'goal-probe'
                 UNION ALL
                 SELECT 'embedding_jobs', entity_id FROM proxiima_core.embedding_jobs
                  WHERE model_id = 'goal-probe'",
            )
            .fetch_all(&mut *tx)
            .await?
            .into_iter()
            .collect();
            let expected: BTreeSet<(String, Uuid)> =
                ["embeddings", "embedding_heads", "embedding_jobs"]
                    .into_iter()
                    .flat_map(|table| expected.iter().map(move |t| (table.to_owned(), *t)))
                    .collect();
            assert_eq!(visible, expected, "{name} reads");
            tx.rollback().await?;
        }
        let authz = context(group, perspective);
        let scope = authz.owner_scope().ok_or("authenticated scope")?;
        let mut tx = proxiima_storage_pg::begin_owner_transaction(&runtime, scope).await?;
        for (entity, expected) in [(goal, 0), (fact, 1)] {
            let deleted: (i64, i64, i64) = sqlx::query_as(
                "WITH e AS (DELETE FROM proxiima_core.embeddings WHERE entity_id = $1 RETURNING 1),
                      h AS (DELETE FROM proxiima_core.embedding_heads WHERE entity_id = $1 RETURNING 1),
                      j AS (DELETE FROM proxiima_core.embedding_jobs WHERE entity_id = $1 RETURNING 1)
                 SELECT (SELECT count(*) FROM e), (SELECT count(*) FROM h), (SELECT count(*) FROM j)",
            )
            .bind(entity)
            .fetch_one(&mut *tx)
            .await?;
            assert_eq!(deleted, (expected, expected, expected), "new(P,P) deletes {entity}");
        }
        tx.rollback().await?;
        runtime.close().await;
        admin.close().await;
        built.shutdown().await;
        Ok(())
    }
    .await;
    result
}

/// A Perspective and an Abstraction with the same payload get one Content row
/// each, so a scope that reads up to Abstractions reuses no Content it cannot
/// see: its derivation succeeds.
#[tokio::test]
async fn a_derivation_meets_no_content_above_its_limit() -> TestResult {
    let split_db = clone_split_core_db("proxiima_kind_rule_content").await?;
    let database = split_db.name().to_owned();
    let result: TestResult = async {
        let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
        let built = boot(
            &database,
            group,
            Arc::new(TestEmbeddingRouter::default()),
            None,
        )
        .await?;
        let tools = built.host().core_mcp_tools();
        let admin_pool = PgPool::connect(&db_url(&database)).await?;
        let admin = stored_context(&admin_pool, group, Role::admin()).await?;
        let fact = remember(&tools, &admin, group, "kindrule twin fact").await?;
        let base = derive(
            &tools,
            &admin,
            group,
            (EntityKind::Abstraction, "twin base"),
            &fact,
        )
        .await?;
        let perspective = derive(
            &tools,
            &admin,
            group,
            (EntityKind::Perspective, "twin"),
            &base,
        )
        .await?;

        let abstractions = stored_context(
            &admin_pool,
            group,
            Role::new(AccessCeiling::Abstraction, AccessCeiling::Abstraction)?,
        )
        .await?;
        let abstraction = derive(
            &tools,
            &abstractions,
            group,
            (EntityKind::Abstraction, "twin"),
            &base,
        )
        .await?;

        let pool = PgPool::connect(&db_url(&database)).await?;
        let contents: Vec<Option<Uuid>> = sqlx::query_scalar(
            "SELECT content_id FROM proxiima_core.memory WHERE t = ANY($1) ORDER BY kind",
        )
        .bind(vec![handle_id(&abstraction)?, handle_id(&perspective)?])
        .fetch_all(&pool)
        .await?;
        assert_eq!(contents.len(), 2);
        assert!(contents.iter().all(Option::is_some), "{contents:?}");
        assert_ne!(contents[0], contents[1], "one Content row per kind");
        pool.close().await;
        built.shutdown().await;
        Ok(())
    }
    .await;
    result
}

/// An outbox consumer that keeps nothing: with one configured, a goal write
/// also writes its `core/goal-change-v1` Fact.
#[derive(Debug)]
struct DiscardIntake;

#[async_trait::async_trait]
impl proxiima::DurableIntake for DiscardIntake {
    async fn accept(
        &self,
        _event: &proxiima::ReceivedEvent,
    ) -> Result<proxiima::Intake, proxiima::IntakeError> {
        Ok(proxiima::Intake::Accepted)
    }
}

/// `Proxiima.Goals.changeFactRead`: a goal-change Fact names its Goal's
/// versions, so a role reads it only when it reads the owner's Goals as well
/// as its Facts. A role that reads (or writes) Facts without Goal reads gets
/// it from no entry or batch read, query or count; search never holds it (the
/// schema declares no projection). The Fact stays with its Goal: it does not
/// transfer.
#[tokio::test]
async fn a_goal_change_fact_is_read_only_by_a_reader_of_its_goal() -> TestResult {
    let split_db = clone_split_core_db("proxiima_goal_change_read").await?;
    let database = split_db.name().to_owned();
    let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
    let other = OwnerId::from(GroupId::new(Uuid::now_v7()));
    let (runtime_url, platform_url) = split_role_urls(&database).await?;
    let source =
        proxiima_core::publication::PublicationSource::new("urn:proxiima:goal-change-read")?;
    let built = Proxiima::<KindRuleApp>::app()
        .configure(|b| {
            b.database_url(runtime_url)
                .store_number(0)
                .platform_database_url(platform_url)
                .owner(group)
                .served_surface(ServedSurface::All)
                .publication(proxiima_core::publication::PublicationConfig::new(source))
                .outbox_intake(Arc::new(DiscardIntake))
        })
        .build()
        .await?;
    let tools = built.host().core_mcp_tools();
    let engine = built.host().engine();
    let admin_pool = PgPool::connect(&db_url(&database)).await?;
    for owner in [group, other] {
        test_fixtures::create_group(&admin_pool, owner.as_group()).await?;
    }
    let admin = stored_context(&admin_pool, group, Role::admin()).await?;
    set_goal(&tools, &admin, group, None).await?;
    let (fact, goal): (Uuid, Uuid) =
        sqlx::query_as("SELECT t, goal_t FROM proxiima_core.goal_change_v1")
            .fetch_one(&admin_pool)
            .await?;
    let names = |seen: &str| seen.contains(&fact.to_string()) || seen.contains(&goal.to_string());
    let admin_facts = engine.memory_counts(&admin).await?.fact;

    for (name, role) in roles() {
        let authz = context(group, role);
        let reads = role.may_read(MemoryKind::Fact) && role.reads_goals();

        let read = engine
            .get_memory(
                &authz,
                &GetMemoryReadRequest {
                    memory_id: MemoryId::new(fact),
                    neighbor_edges: proxiima::NeighborEdges::Structural,
                    at: proxiima::host::ReadAt::Version,
                },
            )
            .await;
        match read {
            Ok(response) => {
                assert!(reads, "{name} reads it");
                let seen = format!("{response:?}");
                assert!(seen.contains(&goal.to_string()), "{name} reads the Goal");
            }
            Err(error) => assert!(!reads && hidden(&error), "{name}: {error}"),
        }
        let batch = engine
            .get_memories(
                &authz,
                &GetMemoriesReadRequest {
                    memory_ids: vec![MemoryId::new(fact)],
                },
            )
            .await?;
        assert_eq!(batch.memories.len(), usize::from(reads), "{name} batch");

        let queried = engine
            .query(
                &authz,
                &QueryRequest {
                    schema_id: Some(proxiima_core::SchemaId::new(
                        "core/goal-change-v1".to_owned(),
                    )),
                    ..QueryRequest::readable()
                },
            )
            .await?;
        assert_eq!(names(&format!("{queried:?}")), reads, "{name} query");

        let facts = engine.memory_counts(&authz).await?.fact;
        assert_eq!(facts, admin_facts - u64::from(!reads), "{name} counts");
    }

    let both = proxiima_core::test_fixtures::authenticated_context(
        AuthzContext::for_subject_with_role(
            UserId::new(Uuid::now_v7()),
            [(group, Role::admin()), (other, Role::admin())],
            AuthPath::HostBearer,
        )
        .with_tool_scope(ToolScope::All),
    );
    let moved = engine
        .transfer_to_owner(
            &both,
            proxiima_core::EntityId::Memory(MemoryId::new(fact)),
            other,
        )
        .await
        .expect_err("a goal change stays with its Goal");
    assert_eq!(moved.code, ErrorCode::InvalidArgument, "{moved}");
    assert!(moved.message.contains("core/goal-change-v1"), "{moved}");

    admin_pool.close().await;
    built.shutdown().await;
    Ok(())
}

/// `Proxiima.Goals.changeFactRead`: a goal-change Fact is no pin target, so
/// no stored row can name it later to a reader without its Goal's read,
/// whether the Fact is erased by then or lives on another owner. An Admin
/// who reads it may not declare it as a derivation's origin, an
/// interpretation's subject, or evidence of a Goal on another owner; a write
/// whose certified reads name it goes ahead without that read pin. The Admin
/// still reads the Fact itself.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "each pin field is refused on one fixture"
)]
async fn a_goal_change_fact_is_no_pin_target() -> TestResult {
    let split_db = clone_split_core_db("proxiima_goal_change_pins").await?;
    let database = split_db.name().to_owned();
    let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
    let other = OwnerId::from(GroupId::new(Uuid::now_v7()));
    let (runtime_url, platform_url) = split_role_urls(&database).await?;
    let source =
        proxiima_core::publication::PublicationSource::new("urn:proxiima:goal-change-pins")?;
    let built = Proxiima::<KindRuleApp>::app()
        .configure(|b| {
            b.database_url(runtime_url)
                .store_number(0)
                .platform_database_url(platform_url)
                .owner(group)
                .served_surface(ServedSurface::All)
                .publication(proxiima_core::publication::PublicationConfig::new(source))
                .outbox_intake(Arc::new(DiscardIntake))
        })
        .build()
        .await?;
    let tools = built.host().core_mcp_tools();
    let engine = built.host().engine();
    let admin_pool = PgPool::connect(&db_url(&database)).await?;
    for owner in [group, other] {
        test_fixtures::create_group(&admin_pool, owner.as_group()).await?;
    }
    let admin = stored_context(&admin_pool, group, Role::admin()).await?;
    set_goal(&tools, &admin, group, None).await?;
    let fact: Uuid = sqlx::query_scalar("SELECT t FROM proxiima_core.goal_change_v1")
        .fetch_one(&admin_pool)
        .await?;
    let change = json!({"handle": fact.to_string()});
    let refused = |name: &str, made: Result<Value, proxiima::CoreMcpError>| match made {
        Ok(value) => Err(format!("{name} pinned the goal-change Fact: {value}")),
        Err(error) if error.to_string().contains("no pin target") => Ok(()),
        Err(error) => Err(format!("{name}: {error}")),
    };

    refused(
        "an origin",
        derive(
            &tools,
            &admin,
            group,
            (EntityKind::Abstraction, "over a change"),
            &change,
        )
        .await,
    )?;
    refused(
        "a subject",
        call(
            &tools,
            &admin,
            group,
            "core_interpret",
            json!({"claim": "kindrule about a change", "confidence": 50,
                   "subjects": [change["handle"]]}),
        )
        .await,
    )?;
    // An administrator of both Groups through stored membership.
    let both_member = stored_member(&admin_pool, group).await?;
    test_fixtures::add_member(
        &admin_pool,
        other.as_group(),
        both_member,
        proxiima_core::Relation::Admin,
    )
    .await?;
    let both = proxiima_core::test_fixtures::authenticated_context(
        AuthzContext::for_subject_with_role(
            both_member,
            [(group, Role::admin()), (other, Role::admin())],
            AuthPath::HostBearer,
        )
        .with_tool_scope(ToolScope::All),
    );
    refused(
        "evidence on another owner",
        call(
            &tools,
            &both,
            other,
            "core_goal",
            json!({"action": "set", "schema_id": "core/simple-text-v1",
                   "title": "kindrule evidence goal", "text": "kindrule evidence goal",
                   "body": {}, "evidence": [change["handle"]]}),
        )
        .await,
    )?;

    let kept = remember(&tools, &admin, group, "kindrule read before").await?;
    let reading = admin.clone().with_read_set(proxiima::host::ReadSet::new(
        [fact, handle_id(&kept)?].map(|memory| proxiima::host::ReadPin::Local {
            memory: MemoryId::new(memory),
            space: group,
        }),
    )?)?;
    let read_pin = handle_id(&remember(&tools, &reading, group, "kindrule reads a change").await?)?;
    let written = engine
        .query(
            &admin,
            &QueryRequest {
                memory_ids: vec![MemoryId::new(read_pin)],
                ..QueryRequest::readable()
            },
        )
        .await?;
    let reads = &written.memories.first().ok_or("the write is stored")?.reads;
    assert_eq!(reads, &[MemoryId::new(handle_id(&kept)?)], "{written:?}");

    engine
        .get_memory(
            &admin,
            &GetMemoryReadRequest {
                memory_id: MemoryId::new(fact),
                neighbor_edges: proxiima::NeighborEdges::None,
                at: proxiima::host::ReadAt::Version,
            },
        )
        .await?;

    admin_pool.close().await;
    built.shutdown().await;
    Ok(())
}
