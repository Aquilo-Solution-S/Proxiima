//! Goal-route count regression: a published old version counts once while a
//! private successor remains invisible to the audience.

use crate::example_engine;

use example_engine::ExampleEngine;
use proxiima::spiice::{SidecarAtom, SidecarHeadsScope, sidecar_heads_by_key};
use proxiima_core::engine::{GetMemoriesReadRequest, GetMemoryReadRequest, SearchReadRequest};
use proxiima_core::storage_ports::MemoryReadPort;
use proxiima_core::test_fixtures::authenticated_context;
use proxiima_core::verbs::goal_write::{
    GoalAuthorship, GoalCreateRequest, GoalTopologyWrite, IdempotencyKey,
};
use proxiima_core::verbs::query::{
    EntityKind, MemorySearchRequest, MemorySearchScope, QueryRequest, SearchMode, SearchOrder,
    SupersessionStatus, TagMatch,
};
use proxiima_core::{
    AuthPath, AuthzContext, DerivedMemory, EmbeddingDim, EmbeddingSpace, FactPayload, FactWrite,
    GoalAudienceGrantInput, GoalHandle, GoalPublicationInput, InterpretationV1, MemoryId,
    MemoryKind, MemoryTarget, PublicationUse, Role, SeriesHandle, SimpleTextGoalV1, SpaceVector,
    StorageError, UserId,
};
use proxiima_example::NoteV1;
use proxiima_example::StampV1;
use uuid::Uuid;

fn auth(user: UserId) -> AuthzContext {
    authenticated_context(AuthzContext::for_subject(user, AuthPath::HostBearer))
}

fn perspective(text: &str, fact: MemoryId, note: MemoryId) -> InterpretationV1 {
    InterpretationV1::fixture(
        text,
        90,
        [(fact, MemoryKind::Fact), (note, MemoryKind::Fact)],
    )
}

#[tokio::test(flavor = "multi_thread")]
#[expect(
    clippy::too_many_lines,
    reason = "read-route acceptance keeps latest-series and audience visibility evidence together"
)]
async fn goal_route_counts_latest_visible_series_once() {
    let host = ExampleEngine::new("proxiima_goal_read_paths", |_| {}).await;
    let owner = UserId::new(Uuid::now_v7());
    let guest = UserId::new(Uuid::now_v7());
    let owner_id = owner.into();
    let owner_auth = auth(owner);
    let guest_auth = auth(guest);
    let notebook = host.notebook(&owner_id).await;
    let mut unit = host.engine.unit_of_work(&owner_auth).await.expect("unit");
    let fact = unit
        .ingest_fact(FactWrite::new(
            owner_id,
            "goal-read-paths",
            &NoteV1 {
                notebook_id: notebook,
                key: "grounding".into(),
                body: "private grounding".into(),
                written_at: time::OffsetDateTime::now_utc(),
            },
        ))
        .await
        .expect("fact")
        .memory_id;
    let stamp = unit
        .ingest_fact(FactWrite::new(
            owner_id,
            StampV1::SCHEMA_ID,
            &StampV1 {
                mark: "published stamp".into(),
            },
        ))
        .await
        .expect("published stamp")
        .memory_id;
    let hidden_stamp = unit
        .ingest_fact(FactWrite::new(
            owner_id,
            StampV1::SCHEMA_ID,
            &StampV1 {
                mark: "hidden stamp".into(),
            },
        ))
        .await
        .expect("hidden stamp")
        .memory_id;
    let published_note = unit
        .ingest_fact(FactWrite::new(
            owner_id,
            NoteV1::SCHEMA_ID,
            &NoteV1 {
                notebook_id: notebook,
                key: "published".into(),
                body: "published note".into(),
                written_at: time::OffsetDateTime::now_utc(),
            },
        ))
        .await
        .expect("published note")
        .memory_id;
    let hidden_note = unit
        .ingest_fact(FactWrite::new(
            owner_id,
            NoteV1::SCHEMA_ID,
            &NoteV1 {
                notebook_id: notebook,
                key: "hidden".into(),
                body: "hidden note".into(),
                written_at: time::OffsetDateTime::now_utc(),
            },
        ))
        .await
        .expect("hidden note")
        .memory_id;
    let first = unit
        .derive_memory(DerivedMemory::interpretation(
            MemoryTarget::Series(SeriesHandle::new(Uuid::now_v7())),
            owner_id,
            "published",
            perspective("published", fact, published_note),
        ))
        .await
        .expect("perspective")
        .memory_id;
    let goal = unit
        .create_goal(GoalCreateRequest {
            owner: owner_id,
            topology: GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new()).expect("topology"),
            title: "Customer".into(),
            text: "Customer audience".into(),
            payload: SimpleTextGoalV1 {},
            request_id: IdempotencyKey::new("goal-read-paths").expect("key"),
            authorship: GoalAuthorship::User,
            author_self_perspective_id: None,
        })
        .await
        .expect("goal");
    unit.commit().await.expect("commit");
    let handle: Uuid = sqlx::query_scalar("SELECT handle FROM proxiima_core.goal WHERE t=$1")
        .bind(goal.goal_id.into_inner())
        .fetch_one(&host.pool)
        .await
        .expect("goal handle");
    let goal = GoalHandle::new(handle);
    host.engine
        .publish_to_goal(
            &owner_auth,
            &GoalPublicationInput {
                goal,
                memory: first,
                permitted_use: PublicationUse::Read,
            },
        )
        .await
        .expect("publish");
    host.engine
        .publish_to_goal(
            &owner_auth,
            &GoalPublicationInput {
                goal,
                memory: stamp,
                permitted_use: PublicationUse::Read,
            },
        )
        .await
        .expect("publish stamp");
    host.engine
        .publish_to_goal(
            &owner_auth,
            &GoalPublicationInput {
                goal,
                memory: published_note,
                permitted_use: PublicationUse::Read,
            },
        )
        .await
        .expect("publish note");
    let private = host
        .engine
        .derive_memory(
            &owner_auth,
            DerivedMemory::interpretation(
                MemoryTarget::Revision(first),
                owner_id,
                "private successor",
                perspective("private successor", fact, published_note),
            ),
        )
        .await
        .expect("private successor");
    host.engine
        .grant_goal_access(
            &owner_auth,
            &GoalAudienceGrantInput {
                goal,
                subject: guest.into(),
                role: Role::viewer().with_goals(proxiima_core::GoalAccess::Reads),
                expires_at: None,
            },
        )
        .await
        .expect("grant");
    let mut search_request = SearchReadRequest {
        search: MemorySearchRequest {
            skip: 0,
            scope: MemorySearchScope::Readable,
            read_owners: Vec::new(),
            query: Some("private successor".into()),
            mode: SearchMode::Lexical,
            supersession: SupersessionStatus::HeadsOnly,
            limit: 1,
            kind: Some(EntityKind::Perspective),
            schema_id: None,
            exclude_schema_ids: Vec::new(),
            tags: Vec::new(),
            tag_match: TagMatch::default(),
            since: None,
            until: None,
            order: SearchOrder::Relevance,
            min_score: None,
            semantic_weight: None,
            after: None,
            route_revisions: Vec::new(),
            semantic: None,
        },
        include_body: false,
        neighbor_edges: proxiima::NeighborEdges::None,
    };
    let mut listing_request = search_request.clone();
    listing_request.search.query = None;
    listing_request.search.order = SearchOrder::Recency;
    let published_listing = host
        .engine
        .search(&guest_auth, &listing_request)
        .await
        .expect("listing retains the published head below a private successor");
    assert_eq!(published_listing.memories.len(), 1);
    assert_eq!(published_listing.memories[0].memory_id, first);
    let head = host
        .engine
        .get_memory(
            &guest_auth,
            &GetMemoryReadRequest {
                memory_id: first,
                neighbor_edges: proxiima::NeighborEdges::None,
                at: proxiima::host::ReadAt::SeriesHead,
            },
        )
        .await
        .expect("published visible head");
    assert_eq!(head.memory.map(|memory| memory.memory_id), Some(first));
    let note_neighbors = host
        .engine
        .get_memory(
            &guest_auth,
            &GetMemoryReadRequest {
                memory_id: published_note,
                neighbor_edges: proxiima::NeighborEdges::Structural,
                at: proxiima::host::ReadAt::Version,
            },
        )
        .await
        .expect("published Note neighbors");
    assert!(
        note_neighbors
            .neighbor_edges
            .iter()
            .any(|edge| edge.source.entity() == proxiima_core::EntityRef::Memory(first))
    );
    assert!(
        note_neighbors
            .neighbor_edges
            .iter()
            .all(|edge| edge.source.entity() != proxiima_core::EntityRef::Memory(private.memory_id))
    );
    host.engine
        .publish_to_goal(
            &owner_auth,
            &GoalPublicationInput {
                goal,
                memory: private.memory_id,
                permitted_use: PublicationUse::Read,
            },
        )
        .await
        .expect("publish private successor");
    let search = host
        .engine
        .search(&guest_auth, &search_request)
        .await
        .expect("Goal-readable search");
    assert_eq!(search.memories.len(), 1);
    assert_eq!(search.memories[0].memory_id, private.memory_id);
    search_request.search.query = None;
    search_request.search.order = SearchOrder::Recency;
    search_request.include_body = true;
    search_request.neighbor_edges = proxiima::NeighborEdges::Structural;
    let listing = host
        .engine
        .search(&guest_auth, &search_request)
        .await
        .expect("Goal-readable listing");
    assert_eq!(listing.memories.len(), 1);
    assert_eq!(listing.memories[0].memory_id, private.memory_id);
    assert_eq!(listing.memories[0].score, 0.0);
    assert!(!listing.payloads.is_empty(), "listing hydrates bodies");
    let owner_search = host
        .engine
        .search(
            &guest_auth,
            &SearchReadRequest {
                search: MemorySearchRequest {
                    skip: 0,
                    scope: MemorySearchScope::Owner(owner_id),
                    read_owners: Vec::new(),
                    query: Some("published".into()),
                    mode: SearchMode::Lexical,
                    supersession: SupersessionStatus::HeadsOnly,
                    limit: 1,
                    kind: Some(EntityKind::Perspective),
                    schema_id: None,
                    exclude_schema_ids: Vec::new(),
                    tags: Vec::new(),
                    tag_match: TagMatch::default(),
                    since: None,
                    until: None,
                    order: SearchOrder::Relevance,
                    min_score: None,
                    semantic_weight: None,
                    after: None,
                    route_revisions: Vec::new(),
                    semantic: None,
                },
                include_body: false,
                neighbor_edges: proxiima::NeighborEdges::None,
            },
        )
        .await;
    assert!(
        owner_search.is_err(),
        "explicit Owner scope must remain owner-only"
    );
    let counts = host
        .engine
        .memory_counts(&guest_auth)
        .await
        .expect("counts");
    assert_eq!(counts.perspective, 1, "published series counts once");
    assert_eq!(counts.fact, 2, "only the published Facts are counted");
    let mut request = QueryRequest::readable();
    request.entity_kind = Some(EntityKind::Perspective);
    let rows = host
        .engine
        .query(&guest_auth, &request)
        .await
        .expect("query");
    assert_eq!(rows.memories.len(), 1);
    assert_eq!(rows.memories[0].id, private.memory_id);
    let exact = host
        .engine
        .get_memory(
            &guest_auth,
            &GetMemoryReadRequest {
                memory_id: first,
                neighbor_edges: proxiima::NeighborEdges::None,
                at: proxiima::host::ReadAt::Version,
            },
        )
        .await
        .expect("published exact version read");
    assert_eq!(exact.memory.map(|memory| memory.memory_id), Some(first));
    let batch = host
        .engine
        .get_memories(
            &guest_auth,
            &GetMemoriesReadRequest {
                memory_ids: vec![
                    first,
                    private.memory_id,
                    fact,
                    stamp,
                    hidden_stamp,
                    published_note,
                    hidden_note,
                ],
            },
        )
        .await
        .expect("published batch read");
    assert_eq!(
        batch
            .memories
            .iter()
            .map(|memory| memory.memory_id)
            .collect::<std::collections::BTreeSet<_>>(),
        [first, private.memory_id, stamp, published_note]
            .into_iter()
            .collect(),
        "batch returns the four published admissions and omits hidden sources"
    );
    let sketches = host
        .engine
        .load_sketches(&guest_auth, &[first, private.memory_id, fact])
        .await
        .expect("Goal sketches");
    assert_eq!(
        sketches
            .iter()
            .map(|row| row.id)
            .collect::<std::collections::BTreeSet<_>>(),
        [first, private.memory_id].into_iter().collect()
    );
    let nodes = host
        .engine
        .lineage_nodes(&guest_auth, &[first, private.memory_id, fact])
        .await
        .expect("Goal lineage nodes");
    assert_eq!(
        nodes
            .iter()
            .map(|row| row.memory_id)
            .collect::<std::collections::BTreeSet<_>>(),
        [first, private.memory_id].into_iter().collect()
    );
    request.supersession = SupersessionStatus::IncludeSuperseded;
    let history = host
        .engine
        .query(&guest_auth, &request)
        .await
        .expect("published history");
    assert_eq!(history.memories.len(), 2);
    assert!(
        history
            .memories
            .iter()
            .all(|memory| [first, private.memory_id].contains(&memory.id))
    );
    let stamp_read = host
        .engine
        .get_memory(
            &guest_auth,
            &GetMemoryReadRequest {
                memory_id: stamp,
                neighbor_edges: proxiima::NeighborEdges::None,
                at: proxiima::host::ReadAt::Version,
            },
        )
        .await
        .expect("published stamp read");
    assert_eq!(
        stamp_read.memory.as_ref().map(|memory| memory.memory_id),
        Some(stamp)
    );
    assert!(
        stamp_read
            .memory
            .as_ref()
            .and_then(|memory| memory.payload.as_ref())
            .and_then(|payload| payload.downcast_ref::<StampV1>())
            .is_some()
    );
    let hidden_read = host
        .engine
        .get_memory(
            &guest_auth,
            &GetMemoryReadRequest {
                memory_id: hidden_stamp,
                neighbor_edges: proxiima::NeighborEdges::None,
                at: proxiima::host::ReadAt::Version,
            },
        )
        .await;
    assert!(hidden_read.is_err(), "unpublished Stamp must remain hidden");
    let note_heads = sidecar_heads_by_key::<NoteV1>(
        &host.tool_ctx(&guest_auth),
        SidecarHeadsScope::Readable,
        &[],
        None,
        100,
    )
    .await
    .expect("published note sidecar head");
    assert_eq!(
        note_heads
            .heads
            .iter()
            .map(|head| head.memory_id)
            .collect::<Vec<_>>(),
        vec![published_note]
    );
    assert_eq!(
        note_heads.heads[0].natural_key[0].1,
        SidecarAtom::Uuid(notebook)
    );
    assert_eq!(
        note_heads.heads[0].natural_key[1].1,
        SidecarAtom::Text("published".into())
    );
    assert!(
        !note_heads
            .heads
            .iter()
            .any(|head| head.memory_id == hidden_note)
    );
    host.pool.close().await;
}

/// A guest who reads an Owner only through an exact Goal publication
/// searches that Owner's vectors at the Owner's minimum route revision: the
/// minimum is the store's, and a search admits it under the guest's scope,
/// which holds no role on the Owner.
#[tokio::test(flavor = "multi_thread")]
#[expect(
    clippy::too_many_lines,
    reason = "the Goal publication setup and both revisions' searches read as one scenario"
)]
async fn a_goal_reader_searches_a_fenced_owner_at_its_minimum_revision_only() {
    let host = ExampleEngine::new("proxiima_goal_read_route_floor", |_| {}).await;
    let owner = UserId::new(Uuid::now_v7());
    let guest = UserId::new(Uuid::now_v7());
    let owner_id = owner.into();
    let owner_auth = auth(owner);
    let guest_auth = auth(guest);
    let mut unit = host.engine.unit_of_work(&owner_auth).await.expect("unit");
    let stamp = unit
        .ingest_fact(FactWrite::new(
            owner_id,
            StampV1::SCHEMA_ID,
            &StampV1 {
                mark: "published stamp".into(),
            },
        ))
        .await
        .expect("stamp")
        .memory_id;
    let goal = unit
        .create_goal(GoalCreateRequest {
            owner: owner_id,
            topology: GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new()).expect("topology"),
            title: "Audience".into(),
            text: "Audience of one stamp".into(),
            payload: SimpleTextGoalV1 {},
            request_id: IdempotencyKey::new("goal-read-route-floor").expect("key"),
            authorship: GoalAuthorship::User,
            author_self_perspective_id: None,
        })
        .await
        .expect("goal");
    unit.commit().await.expect("commit");
    let handle: Uuid = sqlx::query_scalar("SELECT handle FROM proxiima_core.goal WHERE t=$1")
        .bind(goal.goal_id.into_inner())
        .fetch_one(&host.pool)
        .await
        .expect("goal handle");
    let goal = GoalHandle::new(handle);
    host.engine
        .publish_to_goal(
            &owner_auth,
            &GoalPublicationInput {
                goal,
                memory: stamp,
                permitted_use: PublicationUse::Read,
            },
        )
        .await
        .expect("publish stamp");
    host.engine
        .grant_goal_access(
            &owner_auth,
            &GoalAudienceGrantInput {
                goal,
                subject: guest.into(),
                role: Role::viewer().with_goals(proxiima_core::GoalAccess::Reads),
                expires_at: None,
            },
        )
        .await
        .expect("grant");
    sqlx::query(
        "INSERT INTO proxiima_core.embedding_route_revisions (owner_id, min_revision)
         VALUES ($1, 2)",
    )
    .bind(owner.into_inner())
    .execute(&host.pool)
    .await
    .expect("fence the Owner at revision 2");

    let store = example_engine::storage_over(
        host.db.runtime_url(),
        host.db.platform_url(),
        host.engine.registry(),
    )
    .await;
    let scope = guest_auth.owner_scope().expect("guest scope");
    let mut values = vec![0.0; EmbeddingDim::D384.width()];
    values[0] = 1.0;
    let search = |revision| MemorySearchRequest {
        skip: 0,
        scope: MemorySearchScope::Readable,
        read_owners: vec![owner_id],
        query: Some("published stamp".into()),
        mode: SearchMode::Semantic,
        supersession: SupersessionStatus::HeadsOnly,
        limit: 1,
        kind: Some(EntityKind::Fact),
        schema_id: None,
        exclude_schema_ids: Vec::new(),
        tags: Vec::new(),
        tag_match: TagMatch::default(),
        since: None,
        until: None,
        order: SearchOrder::Relevance,
        min_score: None,
        semantic_weight: None,
        after: None,
        route_revisions: vec![(owner_id, Some(revision))],
        semantic: Some(
            SpaceVector::new(
                EmbeddingSpace::new("route-floor", EmbeddingDim::D384),
                values.clone(),
            )
            .expect("query vector"),
        ),
    };
    let projections = host.engine.registry().search_projections();
    let stale = store
        .search_memories(Some(scope), &search(1), projections)
        .await;
    assert!(
        matches!(stale, Err(StorageError::RouteRevisionStale(_))),
        "a revision below the Owner's minimum is refused: {stale:?}"
    );
    store
        .search_memories(Some(scope), &search(2), projections)
        .await
        .expect("the Owner's minimum revision searches");
}
