use crate::authz::{AuthPath, AuthzContext};
use crate::error::ErrorCode;
use crate::verbs::query::{MemorySearchRequest, SearchMode, SearchOrder};
use crate::{Engine, GroupId, MemoryId, OwnerId, SpiiceRegistry, UserId};

type ResolvedAuthz = AuthzContext;

use super::{
    FactCitationReadRequest, FactsCitingObjectReadRequest, GetGraphReadRequest,
    GetMemoryReadRequest, SearchReadRequest,
};

fn engine() -> Engine {
    Engine::new_or_panic_for_tests(
        SpiiceRegistry::new().freeze_or_panic_for_tests(),
        crate::StoragePorts::rejecting_for_tests(),
    )
}

fn tag_probe_ingress(
    _payload: &serde_json::Value,
) -> Result<crate::verbs::schema::ProtocolPayload, String> {
    Err("tag probe ingress is not used".to_owned())
}

const TAG_PROBE_SCHEMA: crate::spiice::contract::SchemaContract =
    crate::spiice::contract::SchemaContract {
        id: crate::spiice::contract::SchemaRef::new("tag-probe", "note", 1),
        kind: crate::verbs::schema::PayloadKind::Fact,
        sidecar_table: Some("proxiima_core.tag_probe_v1"),
        search: crate::spiice::contract::SearchProjectionDecl::None {
            why: "the tag probe has no lexical projection",
            tag_column: Some("labels"),
        },
        embedding: crate::spiice::contract::EmbeddingRecipe::Never {
            why: "the tag probe is metadata-only",
        },
        transfer: crate::spiice::contract::TransferRule::StaysOnKey,
        provenance: crate::spiice::contract::Provenance::None,
        surfaces: &[crate::spiice::spiice0::memory_sidecar(
            "proxiima_core.tag_probe_v1",
            None,
            None,
        )],
        natural_key_columns: crate::NaturalKeyDeclaration::EMPTY,
    };

static TAG_PROBE_SPIICE: crate::spiice::contract::SpiiceContract =
    crate::spiice::contract::SpiiceContract {
        retired_facts: &[],
        spiice_id: "tag-probe",
        ordinal: 92,
        schemas: &[TAG_PROBE_SCHEMA],
        state_surfaces: &[],
        scopes: &[],
        kernel_surfaces: &[],
        tools: &[],
        resources: &[],
        bespoke_erase_legs: &[],
        bespoke_transfer_legs: &[],
        projection: crate::spiice::contract::ProjectionDecl::None {
            why: "the tag probe has no search projection",
        },
        evolutions: &[],
    };

fn tag_probe_engine() -> Engine {
    let mut registry = SpiiceRegistry::new();
    registry.add_contract_or_panic_for_tests(&TAG_PROBE_SPIICE);
    let schema_id = crate::SchemaId::new("tag-probe/note-v1".to_owned());
    let schema_version = crate::SchemaVersion::new(1);
    registry.schemas.push(crate::verbs::schema::SchemaInfo {
        schema_id: schema_id.clone(),
        schema_version,
        kind: crate::verbs::schema::PayloadKind::Fact,
        filter_keys: Vec::new(),
        sidecar_table: Some("proxiima_core.tag_probe_v1".to_owned()),
        natural_key_columns: Vec::new(),
        tombstone: None,
        has_typed_ingress: true,
        listenable: false,
    });
    registry
        .protocol_ingress
        .push(crate::verbs::schema::ProtocolPayloadIngressEntry {
            schema_id,
            schema_version,
            kind: crate::verbs::schema::PayloadKind::Fact,
            ingress: tag_probe_ingress,
            json_schema: None,
            natural_key_declaration: crate::NaturalKeyDeclaration::EMPTY,
        });
    Engine::new_or_panic_for_tests(
        registry.freeze_or_panic_for_tests(),
        crate::StoragePorts::rejecting_for_tests(),
    )
}

/// #479 item 3: every core memory schema displays the field its search
/// declaration indexes as its body, and its declared `tag_column` as its
/// tags.
#[test]
fn core_schemas_display_their_declared_search_fields() {
    let specs = engine().memory_schema_specs();
    let fields = |id: &str| {
        let spec = specs
            .iter()
            .find(|spec| spec.schema_id.as_str() == id)
            .unwrap_or_else(|| panic!("{id} is a registered memory schema"));
        (spec.body_field.as_deref(), spec.tag_field.as_deref())
    };
    assert_eq!(fields("core/agent-note-v1"), (Some("body"), Some("tags")));
    assert_eq!(fields("core/utterance-v1"), (Some("text"), None));
    assert_eq!(fields("core/interpretation-v1"), (Some("claim"), None));
    assert_eq!(
        fields("core/agent-derivation-v1"),
        (Some("body"), Some("tags"))
    );
}

#[test]
fn non_search_schema_uses_its_declared_tag_field() {
    let engine = tag_probe_engine();
    assert!(
        engine
            .registry
            .search_projections()
            .iter()
            .all(|projection| projection.schema_id.as_str() != "tag-probe/note-v1")
    );
    let specs = engine.memory_schema_specs();
    let spec = specs
        .iter()
        .find(|spec| spec.schema_id.as_str() == "tag-probe/note-v1")
        .expect("tag probe schema is registered");
    assert_eq!(spec.tag_field.as_deref(), Some("labels"));
    assert_eq!(spec.display_tags(None), Vec::<String>::new());
}

fn owner() -> OwnerId {
    OwnerId::from(UserId::new(uuid::Uuid::now_v7()))
}

fn group_owner() -> OwnerId {
    OwnerId::from(GroupId::new(uuid::Uuid::now_v7()))
}

fn search_req(owner: &OwnerId) -> SearchReadRequest {
    SearchReadRequest {
        search: MemorySearchRequest {
            read_owners: vec![*owner],
            ..MemorySearchRequest::matching(
                crate::verbs::query::MemorySearchScope::Owner(*owner),
                "needle".into(),
                SearchMode::Lexical,
                8,
            )
        },
        include_body: false,
        neighbor_edges: crate::NeighborEdges::None,
    }
}

fn assert_forbidden(err: &crate::ProtocolError) {
    assert_eq!(err.code, ErrorCode::Forbidden);
}

fn granted_authz(owner: &OwnerId) -> ResolvedAuthz {
    AuthzContext::single_owner(owner, AuthPath::HostBearer)
}

#[tokio::test]
async fn observed_search_rejects_non_facts_before_dispatch() {
    let owner = owner();
    let mut request = search_req(&owner);
    request.search.kind = Some(crate::EntityKind::Perspective);
    request.search.time_basis = crate::verbs::query::SearchTimeBasis::Observed;
    let err = engine()
        .search(&granted_authz(&owner), &request)
        .await
        .expect_err("a Perspective has no occurrence");
    assert_eq!(err.code, ErrorCode::InvalidArgument);
}

#[tokio::test]
async fn a_memory_search_refuses_goals() {
    let owner = owner();
    let mut req = search_req(&owner);
    req.search.kind = Some(crate::EntityKind::Goal);
    let refused = engine().search(&granted_authz(&owner), &req).await;
    let refused = refused.expect_err("a page of memories holds no Goal");
    assert_eq!(refused.code, ErrorCode::InvalidArgument);
}

#[tokio::test]
async fn search_cursors_keep_their_time_basis_across_pages() {
    use crate::verbs::query::{SearchCursor, SearchTimeBasis};

    let owner = owner();
    let mut request = search_req(&owner);
    request.search.kind = Some(crate::EntityKind::Fact);
    let memory_id = MemoryId::new(uuid::Uuid::now_v7());
    for (basis, other) in [
        (SearchTimeBasis::Created, SearchTimeBasis::Observed),
        (SearchTimeBasis::Observed, SearchTimeBasis::Created),
    ] {
        for cursor in [
            SearchCursor::Recency {
                time_basis: basis,
                recency_at: time::OffsetDateTime::UNIX_EPOCH,
                memory_id,
                seen: 1,
            },
            SearchCursor::Relevance {
                time_basis: basis,
                score_bits: 0.5_f32.to_bits(),
                memory_id,
                seen: 1,
            },
        ] {
            let wire = serde_json::to_string(&cursor).expect("encode search cursor");
            if basis == SearchTimeBasis::Created {
                assert!(!wire.contains("time_basis"), "legacy cursor encoding");
            }
            let decoded = serde_json::from_str(&wire).expect("decode search cursor");
            assert_eq!(cursor, decoded);
            request.search.order = cursor.order();
            request.search.after = Some(decoded);
            request.search.time_basis = other;
            let err = engine()
                .search(&granted_authz(&owner), &request)
                .await
                .expect_err("switching clocks must fail before dispatch");
            assert_eq!(err.code, ErrorCode::InvalidArgument);
            assert!(err.to_string().contains("time basis"));
        }
    }
}

#[tokio::test]
async fn search_rejects_out_of_range_floor_weight_and_cursor() {
    use crate::verbs::query::{MAX_RELEVANCE_SEARCH_DEPTH, SearchCursor};

    let owner = owner();
    let engine = engine();
    let authz = granted_authz(&owner);

    let mut bad_floor = search_req(&owner);
    bad_floor.search.min_score = Some(1.5);
    let err = engine
        .search(&authz, &bad_floor)
        .await
        .expect_err("floor above 1.0 must fail");
    assert_eq!(err.code, ErrorCode::InvalidArgument);

    let mut nan_weight = search_req(&owner);
    // Hybrid, so this isolates the bounds rule from the mode rule below.
    nan_weight.search.mode = SearchMode::Hybrid;
    nan_weight.search.semantic_weight = Some(f32::NAN);
    let err = engine
        .search(&authz, &nan_weight)
        .await
        .expect_err("NaN weight must fail");
    assert_eq!(err.code, ErrorCode::InvalidArgument);

    let mut order_mismatch = search_req(&owner);
    order_mismatch.search.after = Some(SearchCursor::Recency {
        time_basis: crate::verbs::query::SearchTimeBasis::Created,
        recency_at: time::OffsetDateTime::UNIX_EPOCH,
        memory_id: MemoryId::new(uuid::Uuid::now_v7()),
        seen: 8,
    });
    let err = engine
        .search(&authz, &order_mismatch)
        .await
        .expect_err("recency cursor with relevance order must fail");
    assert_eq!(err.code, ErrorCode::InvalidArgument);

    let mut too_deep = search_req(&owner);
    too_deep.search.after = Some(SearchCursor::Relevance {
        time_basis: crate::verbs::query::SearchTimeBasis::Created,
        score_bits: 0.5_f32.to_bits(),
        memory_id: MemoryId::new(uuid::Uuid::now_v7()),
        seen: MAX_RELEVANCE_SEARCH_DEPTH + 1,
    });
    let err = engine
        .search(&authz, &too_deep)
        .await
        .expect_err("relevance depth beyond the bound must fail");
    assert_eq!(err.code, ErrorCode::InvalidArgument);
}

/// Only hybrid fuses a lexical and a semantic component, so only
/// hybrid reads the weight between them; storage discards it in the
/// other two modes. Accepting it there returns a ranking that ignored
/// an argument the caller set. `core_search_memories` has always
/// rejected the pairing — the verb it delegates to, which every
/// embedding host and spiice also enters through, did not.
#[tokio::test]
async fn search_rejects_a_fusion_weight_no_mode_would_use() {
    let owner = owner();
    let engine = engine();
    let authz = granted_authz(&owner);

    for mode in [SearchMode::Lexical, SearchMode::Semantic] {
        let mut req = search_req(&owner);
        req.search.mode = mode;
        req.search.semantic_weight = Some(0.5);
        let err = engine
            .search(&authz, &req)
            .await
            .expect_err("a weight outside hybrid must fail");
        assert_eq!(err.code, ErrorCode::InvalidArgument);
        assert!(
            err.message.contains("mode=hybrid"),
            "the error must name the mode that would have used it, got {:?}",
            err.message
        );
    }
}

#[tokio::test]
async fn listing_rejects_semantic_and_score_knobs_at_engine_boundary() {
    let owner = owner();
    let authz = granted_authz(&owner);
    for mutate in [
        |req: &mut SearchReadRequest| req.search.order = SearchOrder::Relevance,
        |req: &mut SearchReadRequest| req.search.mode = SearchMode::Hybrid,
        |req: &mut SearchReadRequest| req.search.min_score = Some(0.1),
        |req: &mut SearchReadRequest| req.search.semantic_weight = Some(0.5),
        |req: &mut SearchReadRequest| {
            req.search.skip = 1;
            req.search.query = Some("needle".into());
        },
        |req: &mut SearchReadRequest| {
            req.search.skip = 1;
            req.search.after = Some(crate::verbs::query::SearchCursor::Recency {
                time_basis: crate::verbs::query::SearchTimeBasis::Created,
                recency_at: time::OffsetDateTime::UNIX_EPOCH,
                memory_id: crate::MemoryId::new(crate::new_memory_uuid(0)),
                seen: 1,
            });
        },
        |req: &mut SearchReadRequest| {
            req.search.semantic = Some(
                crate::SpaceVector::new(
                    crate::EmbeddingSpace::new("test", crate::EmbeddingDim::D384),
                    vec![0.0; 384],
                )
                .expect("matching test vector width"),
            );
        },
    ] {
        let mut req = search_req(&owner);
        req.search.query = None;
        req.search.mode = SearchMode::Lexical;
        req.search.order = SearchOrder::Recency;
        mutate(&mut req);
        let err = engine()
            .search(&authz, &req)
            .await
            .expect_err("invalid listing combination");
        assert_eq!(err.code, ErrorCode::InvalidArgument);
    }
}

#[tokio::test]
async fn search_denies_a_context_without_access() {
    let owner = owner();
    let err = engine()
        .search(
            &crate::test_fixtures::no_access_context(),
            &search_req(&owner),
        )
        .await
        .expect_err("a context without access must fail");
    assert_forbidden(&err);
}

/// A search of several Owners authorizes each of them: one Owner the caller
/// cannot read refuses the whole search, and no Owner reads nothing.
#[tokio::test]
async fn an_owners_search_authorizes_every_owner() {
    #[derive(Debug)]
    struct OneShotResolver(std::sync::atomic::AtomicUsize);
    impl crate::authz::OwnerResolver for OneShotResolver {
        fn resolve(
            &self,
            _authz: &crate::ShownContext<'_>,
            requested: &OwnerId,
        ) -> Result<OwnerId, crate::ProtocolError> {
            let prior = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if prior == 0 {
                Ok(*requested)
            } else {
                Err(crate::ProtocolError::forbidden(
                    "duplicate requested owner invoked resolver twice",
                ))
            }
        }
    }

    let caller = owner();
    let authz = granted_authz(&caller);
    let mut req = search_req(&caller);
    req.search.scope = crate::verbs::query::MemorySearchScope::Owners(vec![caller, caller]);
    let page = engine()
        .search(&authz, &req)
        .await
        .expect("the caller's own Owner, named twice");
    assert!(page.memories.is_empty());

    req.search.scope = crate::verbs::query::MemorySearchScope::Owners(vec![caller, owner()]);
    let err = engine()
        .search(&authz, &req)
        .await
        .expect_err("another person's Owner must refuse the search");
    assert_forbidden(&err);

    req.search.scope = crate::verbs::query::MemorySearchScope::Owners(Vec::new());
    let err = engine()
        .search(&crate::test_fixtures::no_access_context(), &req)
        .await
        .expect_err("a context without access must still fail on an empty owner list");
    assert_forbidden(&err);

    let page = engine()
        .search(&authz, &req)
        .await
        .expect("an authorized caller with no Owners reads nothing, without asking storage");
    assert!(page.memories.is_empty() && !page.has_more);

    // Duplicate requested Owner IDs in `MemorySearchScope::Owners` must be
    // deduplicated before invoking an `OwnerResolver`.
    let one_shot = std::sync::Arc::new(OneShotResolver(std::sync::atomic::AtomicUsize::new(0)));
    let mut registry = SpiiceRegistry::new();
    registry.set_owner_resolver_or_panic_for_tests(one_shot.clone());
    let custom_engine = Engine::new_or_panic_for_tests(
        registry.try_freeze().expect("freeze"),
        crate::StoragePorts::rejecting_with_memory_read(std::sync::Arc::new(
            crate::engine::storage_port_tests::ReadOnlyFake::default(),
        )),
    );
    req.search.scope = crate::verbs::query::MemorySearchScope::Owners(vec![caller, caller]);
    custom_engine
        .search(&authz, &req)
        .await
        .expect("duplicate requested owner invokes resolver once");
    assert_eq!(one_shot.0.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn search_body_or_neighbor_hydration_requires_viewer_relation() {
    let caller = owner();
    let space = group_owner();
    let mut req = search_req(&space);
    req.neighbor_edges = crate::NeighborEdges::Structural;
    let err = engine()
        .search(&granted_authz(&caller), &req)
        .await
        .expect_err("neighbor edges require viewer");
    assert_forbidden(&err);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn readable_search_preserves_authorized_cross_owner_inbound_pins() {
    let owner_a = owner();
    let owner_b = group_owner();
    let hit_a = MemoryId::new(uuid::Uuid::now_v7());
    let pin_from_a = MemoryId::new(uuid::Uuid::now_v7());
    let pin_from_b = MemoryId::new(uuid::Uuid::now_v7());

    let make_read = || {
        let mut inbound_pins_by_owner = std::collections::BTreeMap::new();
        inbound_pins_by_owner.insert(
            owner_a,
            vec![crate::PinNode {
                id: pin_from_a,
                kind: crate::MemoryKind::Abstraction,
                schema_id: crate::SchemaId::new("core/agent-note-v1".into()),
                origins: Vec::new(),
                refs: vec![hit_a],
                goal_refs: Vec::new(),
                guided_by: Vec::new(),
                reads: Vec::new(),
                forked_from: None,
            }],
        );
        inbound_pins_by_owner.insert(
            owner_b,
            vec![crate::PinNode {
                id: pin_from_b,
                kind: crate::MemoryKind::Abstraction,
                schema_id: crate::SchemaId::new("core/agent-note-v1".into()),
                origins: Vec::new(),
                refs: vec![hit_a],
                goal_refs: Vec::new(),
                guided_by: Vec::new(),
                reads: Vec::new(),
                forked_from: None,
            }],
        );
        std::sync::Arc::new(crate::engine::storage_port_tests::ReadOnlyFake {
            search_rows: vec![crate::verbs::query::MemorySearchResult {
                series: uuid::Uuid::nil(),
                is_current: true,
                memory_id: hit_a,
                owner_id: owner_a,
                writer: crate::WriterAttribution {
                    by: owner_a.into_inner(),
                    via: None,
                },
                kind: crate::verbs::query::EntityKind::Fact,
                schema_id: crate::SchemaId::new("core/agent-note-v1".into()),
                created_at: time::OffsetDateTime::UNIX_EPOCH,
                occurred_at: None,
                snippet: String::new(),
                score: 0.9,
                lexical_score: 0.9,
                similarity_score: 0.0,
            }],
            inbound_pins_by_owner,
            ..Default::default()
        })
    };

    let authz = crate::AuthzContext::for_subject_with_role(
        owner_a.as_user(),
        [(owner_b, crate::access::Role::admin())],
        crate::AuthPath::HostBearer,
    );

    // 1. `Readable` preserves the full authorized read set for inbound pins.
    let readable_read = make_read();
    let readable_engine = Engine::new_or_panic_for_tests(
        SpiiceRegistry::new().try_freeze().expect("freeze"),
        crate::StoragePorts::rejecting_with_memory_read(readable_read.clone()),
    );
    let mut readable_req = search_req(&owner_a);
    readable_req.search.scope = crate::verbs::query::MemorySearchScope::Readable;
    readable_req.neighbor_edges = crate::NeighborEdges::Structural;
    let readable_out = readable_engine
        .search(&authz, &readable_req)
        .await
        .expect("readable search");
    let mut readable_sources: Vec<MemoryId> = readable_out
        .neighbor_edges
        .iter()
        .filter_map(|edge| match edge.source.entity() {
            crate::EntityRef::Memory(id) => Some(id),
            crate::EntityRef::Goal(_) => None,
        })
        .collect();
    readable_sources.sort_unstable();
    let mut expected_both = vec![pin_from_a, pin_from_b];
    expected_both.sort_unstable();
    assert_eq!(
        readable_sources, expected_both,
        "Readable search must keep authorized cross-owner inbound pins"
    );
    {
        let readable_neighbor_owners = readable_read.neighbor_read_owners.lock().unwrap();
        assert_eq!(readable_neighbor_owners.len(), 1);
        assert!(readable_neighbor_owners[0].contains(&owner_a));
        assert!(readable_neighbor_owners[0].contains(&owner_b));
    }

    // 2. `Owners` stays scoped per hit Owner so grouping never leaks pins.
    let owners_read = make_read();
    let owners_engine = Engine::new_or_panic_for_tests(
        SpiiceRegistry::new().try_freeze().expect("freeze"),
        crate::StoragePorts::rejecting_with_memory_read(owners_read.clone()),
    );
    let mut owners_req = search_req(&owner_a);
    owners_req.search.scope =
        crate::verbs::query::MemorySearchScope::Owners(vec![owner_a, owner_b]);
    owners_req.neighbor_edges = crate::NeighborEdges::Structural;
    let owners_out = owners_engine
        .search(&authz, &owners_req)
        .await
        .expect("owners search");
    let owners_sources: Vec<MemoryId> = owners_out
        .neighbor_edges
        .iter()
        .filter_map(|edge| match edge.source.entity() {
            crate::EntityRef::Memory(id) => Some(id),
            crate::EntityRef::Goal(_) => None,
        })
        .collect();
    assert_eq!(
        owners_sources,
        vec![pin_from_a],
        "Owners search keeps neighbor hydration scoped per hit Owner"
    );
    assert_eq!(
        *owners_read.neighbor_read_owners.lock().unwrap(),
        vec![vec![owner_a]]
    );
}

/// A Goal can show a hit of an Owner the caller does not read. The hit stays;
/// what it cites is that Owner's.
#[tokio::test]
async fn a_hit_of_an_owner_the_caller_does_not_read_carries_no_citation() {
    let read = OwnerId::from(crate::UserId::new(uuid::Uuid::now_v7()));
    let unread = OwnerId::from(crate::GroupId::new(uuid::Uuid::now_v7()));
    let hit = |owner: OwnerId| crate::verbs::query::MemorySearchResult {
        series: uuid::Uuid::nil(),
        is_current: true,
        memory_id: MemoryId::new(uuid::Uuid::now_v7()),
        owner_id: owner,
        writer: crate::WriterAttribution {
            by: owner.into_inner(),
            via: None,
        },
        kind: crate::verbs::query::EntityKind::Fact,
        schema_id: crate::SchemaId::new("core/agent-note-v1".into()),
        created_at: time::OffsetDateTime::UNIX_EPOCH,
        occurred_at: None,
        snippet: String::new(),
        score: 0.9,
        lexical_score: 0.9,
        similarity_score: 0.0,
    };
    let rows = vec![hit(read), hit(unread)];
    let ids = [rows[0].memory_id, rows[1].memory_id];
    let engine = Engine::new_or_panic_for_tests(
        SpiiceRegistry::new().try_freeze().expect("freeze"),
        crate::StoragePorts::rejecting_with_memory_read(std::sync::Arc::new(
            crate::engine::storage_port_tests::ReadOnlyFake {
                search_rows: rows,
                goal_shows_all: true,
                cited: Some(crate::verbs::query::FactCitationReadback {
                    cited_object_id: uuid::Uuid::now_v7(),
                    cited_object_schema_id: crate::SchemaId::new("core/uploaded-blob-v1".into()),
                }),
                ..Default::default()
            },
        )),
    );
    let authz = crate::AuthzContext::for_subject(read.as_user(), crate::AuthPath::HostBearer);
    let found = engine
        .search(&authz, &search_req(&read))
        .await
        .expect("search");
    let shown: Vec<_> = found.memories.iter().map(|row| row.memory_id).collect();
    assert_eq!(shown, ids);
    assert_eq!(found.citations.keys().collect::<Vec<_>>(), [&ids[0]]);
    assert!(found.payloads.iter().all(|row| row.citation.is_none()));
}

/// The Owners a search reads can include one of which a Goal alone shows rows:
/// the lines around a turn there are asked for no more than its citation.
#[tokio::test]
async fn the_lines_around_a_turn_are_read_in_a_space_the_caller_reads() {
    let read = OwnerId::from(crate::UserId::new(uuid::Uuid::now_v7()));
    let shown_by_a_goal = OwnerId::from(crate::GroupId::new(uuid::Uuid::now_v7()));
    let turn = |owner: OwnerId| crate::verbs::query::MemorySearchResult {
        series: uuid::Uuid::nil(),
        is_current: true,
        memory_id: MemoryId::new(uuid::Uuid::now_v7()),
        owner_id: owner,
        writer: crate::WriterAttribution {
            by: owner.into_inner(),
            via: None,
        },
        kind: crate::verbs::query::EntityKind::Fact,
        schema_id: crate::SchemaId::new("core/utterance-v1".into()),
        created_at: time::OffsetDateTime::UNIX_EPOCH,
        occurred_at: None,
        snippet: String::new(),
        score: 0.9,
        lexical_score: 0.9,
        similarity_score: 0.0,
    };
    let rows = vec![turn(read), turn(shown_by_a_goal)];
    let own = rows[0].memory_id;
    let port = std::sync::Arc::new(crate::engine::storage_port_tests::ReadOnlyFake {
        search_rows: rows,
        cited: Some(crate::verbs::query::FactCitationReadback {
            cited_object_id: uuid::Uuid::now_v7(),
            cited_object_schema_id: crate::SchemaId::new("core/uploaded-blob-v1".into()),
        }),
        ..Default::default()
    });
    let engine = Engine::new_or_panic_for_tests(
        SpiiceRegistry::new().try_freeze().expect("freeze"),
        crate::StoragePorts::rejecting_with_memory_read(port.clone()),
    );
    let found = crate::engine::read_verbs::search_authorized(
        &engine.storage.read_verb,
        &[],
        &[],
        &crate::AuthzContext::for_subject(read.as_user(), crate::AuthPath::HostBearer),
        &[read, shown_by_a_goal],
        &search_req(&read),
    )
    .await
    .expect("search");
    assert_eq!(found.memories.len(), 2);
    assert_eq!(*port.next_of.lock().unwrap(), [own]);
    assert_eq!(found.citations.keys().collect::<Vec<_>>(), [&own]);
}

#[tokio::test]
async fn get_memory_denies_a_context_without_access() {
    let req = GetMemoryReadRequest {
        memory_id: MemoryId::new(uuid::Uuid::now_v7()),
        neighbor_edges: crate::NeighborEdges::None,
        at: crate::storage_ports::other_stores::ReadAt::Version,
    };
    let err = engine()
        .get_memory(&crate::test_fixtures::no_access_context(), &req)
        .await
        .expect_err("a context without access must fail");
    assert_forbidden(&err);
}

#[tokio::test]
async fn get_memory_absent_or_invisible_is_not_found() {
    let owner = owner();
    let req = GetMemoryReadRequest {
        memory_id: MemoryId::new(uuid::Uuid::now_v7()),
        neighbor_edges: crate::NeighborEdges::None,
        at: crate::storage_ports::other_stores::ReadAt::Version,
    };
    let err = engine()
        .get_memory(&granted_authz(&owner), &req)
        .await
        .expect_err("missing inspect is not-found, not an entry Forbidden");
    assert_eq!(err.code, ErrorCode::NotFound);
    assert!(err.message.contains("memory not found"));
}

#[tokio::test]
async fn embedding_job_diagnostics_refuses_too_many_units_before_storage() {
    let owner = owner();
    let entities = (0..=crate::MAX_EMBEDDING_DIAGNOSTIC_UNITS)
        .map(|_| MemoryId::new(uuid::Uuid::now_v7()))
        .collect::<Vec<_>>();
    let err = engine()
        .embedding_job_diagnostics(&granted_authz(&owner), &owner, &entities)
        .await
        .expect_err("over the bound");
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert!(err.message.contains("256"), "{}", err.message);
}

#[tokio::test]
async fn embedding_job_diagnostics_of_no_units_is_empty_after_authorization() {
    let owner = owner();
    let rows = engine()
        .embedding_job_diagnostics(&granted_authz(&owner), &owner, &[])
        .await
        .expect("no units");
    assert!(rows.is_empty());
    let err = engine()
        .embedding_job_diagnostics(&crate::test_fixtures::no_access_context(), &owner, &[])
        .await
        .expect_err("a context without access");
    assert_forbidden(&err);
}

#[tokio::test]
async fn get_graph_denies_a_context_without_access() {
    let owner = owner();
    let req = GetGraphReadRequest { owner };
    let err = engine()
        .get_graph(&crate::test_fixtures::no_access_context(), &req)
        .await
        .expect_err("a context without access must fail");
    assert_forbidden(&err);
}

#[tokio::test]
async fn read_fact_citation_denies_a_context_without_access() {
    let req = FactCitationReadRequest {
        fact_memory_id: MemoryId::new(uuid::Uuid::now_v7()),
    };
    let err = engine()
        .read_fact_citation(&crate::test_fixtures::no_access_context(), &req)
        .await
        .expect_err("a context without access must fail");
    assert_forbidden(&err);
}

#[tokio::test]
async fn facts_citing_object_denies_a_context_without_access() {
    let req = FactsCitingObjectReadRequest {
        cited_object_id: uuid::Uuid::now_v7(),
        limit: 50,
        after: None,
    };
    let err = engine()
        .facts_citing_object(&crate::test_fixtures::no_access_context(), &req)
        .await
        .expect_err("a context without access must fail");
    assert_forbidden(&err);
}

/// `Proxiima.Search.showsNextTurn` as the search read applies it.
#[test]
fn shows_next_turn_matches_ledger_vectors() {
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../tests/ledger_vectors.json"))
            .expect("ledger vectors are valid JSON");
    let rows = vectors["Proxiima.Search.showsNextTurn"]
        .as_array()
        .expect("ledger rows");
    assert_eq!(rows.len(), 4);
    for row in rows {
        let [ranked, readable] = [0, 1].map(|at| row["in"][at].as_bool().expect("a flag"));
        assert_eq!(
            row["out"],
            super::shows_next_turn(ranked, readable),
            "{row}"
        );
    }
}
