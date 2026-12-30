use super::{
    LaneArm, MemoryKind, MergeKind, OwnerLane, PageCursor, ResumePoint, SearchMemoriesArgs,
    SearchMemoriesMode, SearchMemoriesSupersession, cursor_positions, decode_cursor, encode_cursor,
    statements, truncate_body, validate_body_max_chars, validate_list_caps, validate_listing_args,
    validate_score_args,
};
use crate::ToolError;
use crate::catalog::contract::Tool;
use crate::verbs::query::{
    SearchCursor, SearchMode, SearchOrder, TagMatch,
    hybrid_degraded_to_lexical as degraded_to_lexical,
};
use crate::{MemoryId, OwnerId};
use crate::{SpiiceServices, ToolCaller};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

fn args(mode: SearchMemoriesMode) -> SearchMemoriesArgs {
    SearchMemoriesArgs {
        query: Some("needle".into()),
        mode: Some(mode),
        limit: 8,
        supersession: SearchMemoriesSupersession::HeadsOnly,
        kind: None,
        schema_id: None,
        exclude_schema_ids: Vec::new(),
        tags: Vec::new(),
        tag_match: TagMatch::Any,
        time_basis: super::SearchTimeBasis::Created,
        since: None,
        until: None,
        order: Some(SearchOrder::Relevance),
        min_score: None,
        semantic_weight: None,
        neighbor_edges: crate::NeighborEdges::None,
        include_body: false,
        body_max_chars: None,
        spaces: Vec::new(),
        all_spaces: false,
        cursor: None,
        stores: None,
        skip: 0,
    }
}

#[test]
fn effective_order_matches_the_ledger_and_binds_the_same_cursor_when_omitted() {
    use serde_json::json;
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../../tests/ledger_vectors.json")).unwrap();
    let rows = vectors["Proxiima.Search.effectiveOrder"]
        .as_array()
        .unwrap();
    assert_eq!(rows.len(), 6);
    for row in rows {
        let query = row["in"][0].as_bool().unwrap().then_some("needle");
        let mut wire = json!({"tags": ["test"]});
        if let Some(text) = query {
            wire["query"] = json!(text);
        }
        let omitted = row["in"][1] == "omitted";
        if !omitted {
            wire["order"] = row["in"][1].clone();
        }
        let parsed: SearchMemoriesArgs = serde_json::from_value(wire.clone()).unwrap();
        let actual = match validate_listing_args(&parsed, query.is_some()) {
            Ok(()) => json!(parsed.order()),
            Err(ToolError::InvalidInput(_)) => json!("refused"),
            Err(other) => panic!("unexpected failure {other}"),
        };
        assert_eq!(actual, row["out"], "{wire}");
        if omitted {
            wire["order"] = row["out"].clone();
            let explicit: SearchMemoriesArgs = serde_json::from_value(wire).unwrap();
            let fingerprint = |args| super::search_fingerprint(query, args, None, None, &[]);
            assert_eq!(fingerprint(&parsed), fingerprint(&explicit));
        }
    }
    let recency: SearchMemoriesArgs =
        serde_json::from_value(json!({"query":"needle","order":"Recency"})).unwrap();
    assert_eq!(recency.order(), SearchOrder::Recency);
    for bad in [json!("unknown"), json!(null), json!(false)] {
        assert!(serde_json::from_value::<SearchMemoriesArgs>(json!({"order":bad})).is_err());
    }
}

#[test]
fn listing_requires_recency_and_rejects_query_only_knobs() {
    let mut listing = args(SearchMemoriesMode::Lexical);
    listing.query = None;
    listing.mode = None;
    listing.order = Some(SearchOrder::Relevance);
    assert!(validate_listing_args(&listing, false).is_err());
    listing.order = Some(SearchOrder::Recency);
    listing.min_score = Some(0.1);
    assert!(validate_listing_args(&listing, false).is_err());
    listing.min_score = None;
    listing.semantic_weight = Some(0.5);
    assert!(validate_listing_args(&listing, false).is_err());
    listing.semantic_weight = None;
    listing.mode = Some(SearchMemoriesMode::Lexical);
    assert!(validate_listing_args(&listing, false).is_err());
}

#[test]
fn skip_windows_only_a_recency_listing() {
    let mut search = args(SearchMemoriesMode::Lexical);
    search.skip = 3;
    for order in [SearchOrder::Relevance, SearchOrder::Recency] {
        search.order = Some(order);
        assert!(matches!(
            super::validate_skip(&search, true),
            Err(ToolError::InvalidInput(message)) if message.starts_with("skip applies only to a listing")
        ));
    }
    let mut listing = search;
    listing.query = None;
    listing.mode = None;
    listing.order = Some(SearchOrder::Relevance);
    assert!(super::validate_skip(&listing, false).is_err());
    listing.order = Some(SearchOrder::Recency);
    assert!(super::validate_skip(&listing, false).is_ok());
}

/// `skip` is part of the listing's fingerprint: a cursor continues only the
/// window that minted it, with the same `skip` beside it.
#[test]
fn a_cursor_continues_only_the_window_that_minted_it() {
    let mut listing = args(SearchMemoriesMode::Lexical);
    listing.query = None;
    listing.mode = None;
    listing.order = Some(SearchOrder::Recency);
    let fingerprint = |skip: u32| {
        let mut window = args(SearchMemoriesMode::Lexical);
        window.query = None;
        window.mode = None;
        window.order = Some(SearchOrder::Recency);
        window.skip = skip;
        super::search_fingerprint(None, &window, None, None, &[])
    };
    let cursor = PageCursor::Plain(ResumePoint::Keyset(SearchCursor::Recency {
        time_basis: crate::verbs::query::SearchTimeBasis::Created,
        recency_at: time::OffsetDateTime::UNIX_EPOCH,
        memory_id: MemoryId::new(crate::new_memory_uuid(0)),
        seen: 2,
    }));
    assert_eq!(
        fingerprint(0),
        super::search_fingerprint(None, &listing, None, None, &[]),
        "without a skip the fingerprint is unchanged"
    );
    let skipped = encode_cursor(&cursor, &fingerprint(200));
    assert_eq!(decode_cursor(&skipped, &fingerprint(200)).unwrap(), cursor);
    let unskipped = encode_cursor(&cursor, &fingerprint(0));
    for (token, other) in [(&skipped, 0), (&skipped, 300), (&unskipped, 200)] {
        assert!(matches!(
            decode_cursor(token, &fingerprint(other)),
            Err(ToolError::InvalidInput(message)) if message.contains("does not match this query")
        ));
    }
}

#[test]
fn stores_require_numbers_in_the_store_number_range() {
    for stores in [
        serde_json::json!(["wiki"]),
        serde_json::json!([65536]),
        serde_json::json!([-1]),
    ] {
        assert!(
            serde_json::from_value::<SearchMemoriesArgs>(
                serde_json::json!({"query": "needle", "stores": stores})
            )
            .is_err()
        );
    }
}

/// Another store's hit names the owner its store reported, as a read of that
/// memory does, and an embedder parses the hit back into its type.
#[test]
fn another_stores_hit_names_the_owner_its_store_reported() {
    use crate::storage_ports::other_stores::RemoteHit;

    let owner = crate::OwnerId::new(uuid::Uuid::from_u128(7));
    let hit = super::remote_hit_output(
        crate::catalog::core_tools::written_by::Asker::person(1),
        1,
        RemoteHit {
            series: uuid::Uuid::from_u128(9),
            is_current: false,
            owner,
            ..RemoteHit::fixture(crate::new_memory_uuid(1))
        },
        false,
        crate::MAX_TEXT_CAP_CHARS,
    );
    let wire = serde_json::to_value(hit.said_once(SearchMemoriesSupersession::All));
    let wire = wire.expect("wire output");
    assert_eq!(wire["space"], serde_json::json!(owner.to_string()));
    assert_eq!(wire["store"], serde_json::json!(1));
    assert_eq!(wire["series"], serde_json::json!(uuid::Uuid::from_u128(9)));
    assert_eq!(wire["is_current"], serde_json::json!(false));
    let parsed: super::SearchMemoryOutput =
        serde_json::from_value(wire).expect("an embedder parses the hit");
    assert_eq!(parsed.space, owner.to_string());
}

#[test]
fn local_and_remote_search_outputs_keep_the_recorded_writer() {
    use crate::storage_ports::other_stores::RemoteHit;
    use crate::verbs::query::{EntityKind, MemorySearchResult};
    use crate::{SchemaId, WriterAttribution};

    let store = 1;
    for via in [None, Some(uuid::Uuid::from_u128(3))] {
        let writer = WriterAttribution {
            by: uuid::Uuid::from_u128(2),
            via,
        };
        let local = super::search_memory_output(
            crate::catalog::core_tools::written_by::Asker::person(1),
            &crate::catalog::core_tools::memory_spaces::ResolvedMemorySpace {
                key: "current".into(),
                label: "Your own space".into(),
                owner: crate::OwnerId::new(uuid::Uuid::from_u128(4)),
            },
            MemorySearchResult {
                series: uuid::Uuid::nil(),
                is_current: true,
                memory_id: MemoryId::new(crate::new_memory_uuid(0)),
                owner_id: crate::OwnerId::new(uuid::Uuid::from_u128(4)),
                writer,
                kind: EntityKind::Fact,
                schema_id: SchemaId::new("core/agent-note-v1".into()),
                created_at: time::OffsetDateTime::UNIX_EPOCH,
                occurred_at: Some(time::OffsetDateTime::UNIX_EPOCH),
                snippet: "stored note".into(),
                score: 1.0,
                lexical_score: 1.0,
                similarity_score: 0.0,
            },
            Vec::new(),
            None,
            None,
            None,
        );
        let remote = super::remote_hit_output(
            crate::catalog::core_tools::written_by::Asker::person(1),
            store,
            RemoteHit {
                writer,
                owner: crate::OwnerId::new(uuid::Uuid::from_u128(4)),
                ..RemoteHit::fixture(crate::new_memory_uuid(store))
            },
            false,
            crate::MAX_TEXT_CAP_CHARS,
        );
        for output in [local, remote] {
            let wire = wire(output);
            assert_eq!(wire["by"], serde_json::json!(writer.by));
            let via = writer.via.map(|via| serde_json::json!(via));
            assert_eq!(wire.get("via"), via.as_ref());
            assert_eq!(wire["written_by"], "another member, not your user");
        }
    }
}

#[test]
fn a_citing_hit_names_its_cited_object_and_an_uncited_hit_has_no_citation() {
    use crate::storage_ports::other_stores::RemoteHit;
    use crate::verbs::query::{EntityKind, FactCitationReadback, MemorySearchResult};
    use crate::{SchemaId, WriterAttribution};

    let writer = WriterAttribution {
        by: uuid::Uuid::from_u128(2),
        via: None,
    };
    let cited = FactCitationReadback {
        cited_object_id: uuid::Uuid::from_u128(9),
        cited_object_schema_id: SchemaId::new("core/uploaded-blob-v1".into()),
    };
    let local = |citation: Option<&FactCitationReadback>| {
        super::search_memory_output(
            crate::catalog::core_tools::written_by::Asker::person(1),
            &crate::catalog::core_tools::memory_spaces::ResolvedMemorySpace {
                key: "current".into(),
                label: "Your own space".into(),
                owner: crate::OwnerId::new(uuid::Uuid::from_u128(4)),
            },
            MemorySearchResult {
                series: uuid::Uuid::nil(),
                is_current: true,
                memory_id: MemoryId::new(crate::new_memory_uuid(0)),
                owner_id: crate::OwnerId::new(uuid::Uuid::from_u128(4)),
                writer,
                kind: EntityKind::Fact,
                schema_id: SchemaId::new("core/agent-note-v1".into()),
                created_at: time::OffsetDateTime::UNIX_EPOCH,
                occurred_at: Some(time::OffsetDateTime::UNIX_EPOCH),
                snippet: "stored note".into(),
                score: 1.0,
                lexical_score: 1.0,
                similarity_score: 0.0,
            },
            Vec::new(),
            None,
            None,
            citation,
        )
    };
    let remote = |citation: Option<FactCitationReadback>| {
        super::remote_hit_output(
            crate::catalog::core_tools::written_by::Asker::person(1),
            1,
            RemoteHit {
                citation,
                ..RemoteHit::fixture(crate::new_memory_uuid(1))
            },
            false,
            crate::MAX_TEXT_CAP_CHARS,
        )
    };
    let expected = serde_json::json!({
        "cited_object_id": cited.cited_object_id.to_string(),
        "cited_object_schema_id": "core/uploaded-blob-v1",
    });
    for (citing, uncited) in [
        (local(Some(&cited)), local(None)),
        (remote(Some(cited.clone())), remote(None)),
    ] {
        let (citing, uncited) = (wire(citing), wire(uncited));
        assert_eq!(citing["citation"], expected);
        assert_eq!(uncited.get("citation"), None);
    }
}

/// The answer that shows `found`, of a search for the newest versions.
fn wire(found: super::FoundMemory) -> serde_json::Value {
    serde_json::to_value(found.said_once(SearchMemoriesSupersession::HeadsOnly))
        .expect("wire output")
}

/// A local hit of an agent note whose search matched `snippet`, ranked
/// over the payload row its storage loaded.
pub(super) fn ranked_note_hit(
    payload: &crate::MemoryGraphPayloadRow,
    snippet: &str,
) -> super::RankedMemoryOutput {
    use crate::SchemaId;
    use crate::verbs::query::{EntityKind, MemorySearchResult};

    super::ranked_hit(
        crate::catalog::core_tools::written_by::Asker::person(1),
        time::OffsetDateTime::UNIX_EPOCH,
        &crate::catalog::core_tools::memory_spaces::ResolvedMemorySpace {
            key: "current".into(),
            label: "Your own space".into(),
            owner: crate::OwnerId::new(uuid::Uuid::from_u128(4)),
        },
        MemorySearchResult {
            series: uuid::Uuid::nil(),
            is_current: true,
            memory_id: payload.memory_id,
            owner_id: crate::OwnerId::new(uuid::Uuid::from_u128(4)),
            writer: crate::WriterAttribution {
                by: uuid::Uuid::from_u128(2),
                via: None,
            },
            kind: EntityKind::Fact,
            schema_id: SchemaId::new("core/agent-note-v1".into()),
            created_at: time::OffsetDateTime::UNIX_EPOCH,
            occurred_at: Some(time::OffsetDateTime::UNIX_EPOCH),
            snippet: snippet.into(),
            score: 1.0,
            lexical_score: 1.0,
            similarity_score: 0.0,
        },
        Some(payload),
        None,
        None,
    )
}

/// The payload row of a loaded agent note: a title and no offered fields.
pub(super) fn note_payload(title: &str) -> crate::MemoryGraphPayloadRow {
    crate::MemoryGraphPayloadRow {
        memory_id: MemoryId::new(crate::new_memory_uuid(0)),
        tags: Some(Vec::new()),
        title: Some(title.into()),
        body: None,
        turn: None,
        next_turn: None,
        person_reply: None,
        replies_to: None,
        turns_around: Vec::new(),
        citation: None,
    }
}

#[test]
fn a_hit_whose_snippet_differs_from_its_title_carries_the_title() {
    let title = "Saturday problem";
    let snippet = "The week decides the year";
    let hit = ranked_note_hit(&note_payload(title), snippet);
    assert_eq!(hit.output.title.as_deref(), Some(title));
    assert_eq!(hit.output.snippet, snippet);
    assert_ne!(hit.output.snippet, title);
}

#[test]
fn score_args_reject_out_of_range_and_non_hybrid_weight() {
    let mut floor_too_high = args(SearchMemoriesMode::Hybrid);
    floor_too_high.min_score = Some(1.01);
    assert!(matches!(
        validate_score_args(&floor_too_high),
        Err(ToolError::InvalidInput(message)) if message.contains("min_score")
    ));

    let mut nan_floor = args(SearchMemoriesMode::Hybrid);
    nan_floor.min_score = Some(f32::NAN);
    assert!(validate_score_args(&nan_floor).is_err());

    let mut weight_out_of_range = args(SearchMemoriesMode::Hybrid);
    weight_out_of_range.semantic_weight = Some(-0.1);
    assert!(matches!(
        validate_score_args(&weight_out_of_range),
        Err(ToolError::InvalidInput(message)) if message.contains("semantic_weight")
    ));

    // An explicit weight outside hybrid mode is a contradiction, not a
    // silently ignored knob.
    let mut lexical_weight = args(SearchMemoriesMode::Lexical);
    lexical_weight.semantic_weight = Some(0.5);
    assert!(matches!(
        validate_score_args(&lexical_weight),
        Err(ToolError::InvalidInput(message)) if message.contains("mode=hybrid")
    ));

    let mut valid = args(SearchMemoriesMode::Hybrid);
    valid.min_score = Some(0.25);
    valid.semantic_weight = Some(1.0);
    assert!(validate_score_args(&valid).is_ok());

    let mut omitted_mode = valid;
    omitted_mode.mode = None;
    assert!(validate_score_args(&omitted_mode).is_ok());
}

#[test]
fn cursor_round_trips_and_rejects_foreign_or_garbled_tokens() {
    let cursor = SearchCursor::Relevance {
        time_basis: crate::verbs::query::SearchTimeBasis::Created,
        score_bits: 0.75_f32.to_bits(),
        memory_id: MemoryId::new(crate::new_memory_uuid(0)),
        seen: 42,
    };
    let token = encode_cursor(&PageCursor::Plain(ResumePoint::Keyset(cursor)), "fp-aaaa");
    assert_eq!(
        token,
        super::SEARCH_CURSOR.encode("fp-aaaa", &cursor),
        "retain the plain keyset wire shape"
    );
    let empty = super::SEARCH_CURSOR.encode("fp-aaaa", &serde_json::Value::Null);
    assert!(decode_cursor(&empty, "fp-aaaa").is_err());
    assert_eq!(
        decode_cursor(&token, "fp-aaaa").unwrap(),
        PageCursor::Plain(ResumePoint::Keyset(cursor))
    );

    // Same token replayed against a different query shape.
    match decode_cursor(&token, "fp-bbbb") {
        Err(ToolError::InvalidInput(message)) => {
            assert!(message.contains("does not match this query"), "{message}");
        }
        other => panic!("expected fingerprint mismatch, got {other:?}"),
    }

    // Not base64 / not our envelope.
    for garbage in ["%%%", "bm90LWpzb24"] {
        match decode_cursor(garbage, "fp-aaaa") {
            Err(ToolError::InvalidInput(message)) => {
                assert!(message.contains("malformed cursor"), "{message}");
            }
            other => panic!("expected malformed cursor error, got {other:?}"),
        }
    }
}

#[test]
fn fingerprint_binds_query_presence_and_canonical_exclusions() {
    let lanes = Vec::new();
    let mut query_args = args(SearchMemoriesMode::Lexical);
    query_args.exclude_schema_ids = vec!["b".into(), "a".into(), "a".into()];
    let with_query = super::query_fingerprint(Some("needle"), &query_args, None, None, &lanes);
    let reordered = {
        query_args.exclude_schema_ids = vec!["a".into(), "b".into()];
        super::query_fingerprint(Some("needle"), &query_args, None, None, &lanes)
    };
    assert_eq!(with_query, reordered);
    let without_query = super::query_fingerprint(None, &query_args, None, None, &lanes);
    assert_ne!(with_query, without_query);
    query_args.exclude_schema_ids = vec!["c".into()];
    assert_ne!(
        without_query,
        super::query_fingerprint(None, &query_args, None, None, &lanes)
    );
}

#[test]
fn exclusion_length_is_bounded() {
    let mut request = args(SearchMemoriesMode::Lexical);
    request.exclude_schema_ids = (0..=super::MAX_EXCLUDED_SCHEMA_IDS)
        .map(|index| format!("schema-{index}"))
        .collect();
    assert!(matches!(
        validate_list_caps(&request),
        Err(ToolError::InvalidInput(message)) if message.contains("exclude_schema_ids")
    ));
}

#[tokio::test]
async fn listing_does_not_call_embedding_client() {
    #[derive(Debug)]
    struct CountingEmbedding(AtomicUsize);
    #[async_trait::async_trait]
    impl crate::embedding::EmbeddingClient for CountingEmbedding {
        async fn embed(&self, _text: &str) -> Result<Vec<f32>, crate::embedding::LlmError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(vec![0.0; 384])
        }
        fn model_id(&self) -> &'static str {
            "listing-test"
        }
        fn dim(&self) -> usize {
            384
        }
    }
    let client = Arc::new(CountingEmbedding(AtomicUsize::new(0)));
    let bound = crate::embedding::BoundEmbeddingClient::bind(client.clone()).expect("test client");
    let router = Arc::new(crate::test_fixtures::TestEmbeddingRouter::default());
    router.set_default(bound);
    let registry = crate::SpiiceRegistry::new().freeze_or_panic_for_tests();
    let engine = Arc::new(
        crate::Engine::new_or_panic_for_tests(
            registry.clone(),
            crate::StoragePorts::rejecting_for_tests(),
        )
        .with_embedding_router(router),
    );
    let owner = crate::OwnerId::from(crate::UserId::new(uuid::Uuid::now_v7()));
    let authz = crate::AuthzContext::single_owner(&owner, crate::AuthPath::HostBearer);
    let ctx = || {
        crate::test_fixtures::tool_ctx_on(
            owner,
            authz.clone(),
            engine.clone(),
            SpiiceServices::default(),
            ToolCaller::new("test", "test", "0"),
        )
    };
    let mut listing = args(SearchMemoriesMode::Lexical);
    listing.query = None;
    listing.mode = None;
    listing.order = Some(SearchOrder::Recency);
    let listed = <super::SearchMemoriesTool as Tool>::call(ctx(), listing)
        .await
        .expect("a listing passes validation");
    assert_eq!(listed.mode, None, "a listing reports no ranking mode");
    assert_eq!(
        client.0.load(Ordering::SeqCst),
        0,
        "a listing embeds nothing"
    );
    // The control: a hybrid query on the same fixture embeds its query once.
    let _ =
        <super::SearchMemoriesTool as Tool>::call(ctx(), args(SearchMemoriesMode::Hybrid)).await;
    assert_eq!(
        client.0.load(Ordering::SeqCst),
        1,
        "a hybrid query embeds once"
    );
}

#[test]
fn search_mode_and_supersession_accept_mixed_case() {
    assert!(matches!(
        serde_json::from_value::<SearchMemoriesMode>(serde_json::json!("Hybrid")).unwrap(),
        SearchMemoriesMode::Hybrid
    ));
    assert!(matches!(
        serde_json::from_value::<SearchMemoriesMode>(serde_json::json!("SEMANTIC")).unwrap(),
        SearchMemoriesMode::Semantic
    ));
    assert!(matches!(
        serde_json::from_value::<SearchMemoriesMode>(serde_json::json!("lexical")).unwrap(),
        SearchMemoriesMode::Lexical
    ));
    assert!(matches!(
        serde_json::from_value::<SearchMemoriesSupersession>(serde_json::json!("HeadsOnly"))
            .unwrap(),
        SearchMemoriesSupersession::HeadsOnly
    ));
    assert!(matches!(
        serde_json::from_value::<SearchMemoriesSupersession>(serde_json::json!("all")).unwrap(),
        SearchMemoriesSupersession::All
    ));
}

#[test]
fn score_based_spiice_warning_keeps_its_existing_contract() {
    // The public spiice helper retains its score heuristic. Served memory
    // search instead observes route availability, covered by its PG test.
    assert!(degraded_to_lexical(SearchMode::Hybrid, false, false));
    // Hybrid with a real semantic score → healthy.
    assert!(!degraded_to_lexical(SearchMode::Hybrid, false, true));
    // Hybrid with no results at all → a genuine no-match, not degradation.
    assert!(!degraded_to_lexical(SearchMode::Hybrid, true, false));
    // Pure Semantic never reports lexical degradation (no lexical branch runs).
    assert!(!degraded_to_lexical(SearchMode::Semantic, false, false));
    // Lexical is never degraded.
    assert!(!degraded_to_lexical(SearchMode::Lexical, false, false));
}

pub(super) fn lane(owner: u128, space: Option<&str>) -> OwnerLane {
    let owner = OwnerId::from(crate::UserId::new(uuid::Uuid::from_u128(owner)));
    OwnerLane {
        space: crate::catalog::core_tools::memory_spaces::ResolvedMemorySpace {
            key: owner.to_string(),
            label: owner.to_string(),
            owner,
        },
        arm: space.map_or(LaneArm::Lexical, |model| LaneArm::Semantic {
            query: crate::SpaceVector::new(
                crate::EmbeddingSpace::new(model, crate::EmbeddingDim::D1024),
                vec![0.0; 1024],
            )
            .expect("1024 wide"),
            wording: "needle".into(),
        }),
    }
}

#[test]
fn only_a_fusing_lane_binds_the_hybrid_window_and_rank_offset() {
    let bind = |lanes: Vec<OwnerLane>, window, rank_offset| {
        super::bind_hybrid_window("fp".into(), &statements(lanes), window, rank_offset)
    };
    let fusing = || {
        let mut fusing = lane(2, Some("m"));
        let LaneArm::Semantic { query, wording } = fusing.arm else {
            unreachable!("a semantic lane")
        };
        fusing.arm = LaneArm::Hybrid { query, wording };
        vec![lane(1, None), fusing]
    };
    let current = bind(fusing(), 200, 20);
    assert_ne!(current, bind(fusing(), 1_000, 20));
    assert_ne!(current, bind(fusing(), 200, 60));
    assert_ne!(current, "fp");
    // A legacy cursor minted before `rankOffset` was bound hashed only `(fp, window)`.
    let legacy = crate::catalog::cursor::fingerprint(
        &serde_json::to_string(&("fp", 200_u32)).expect("legacy canon"),
    );
    assert_ne!(current, legacy);
    let unfused = || {
        let degraded = OwnerLane {
            arm: LaneArm::Degraded,
            ..lane(3, None)
        };
        [
            Vec::new(),
            vec![lane(1, None)],
            vec![lane(1, Some("m"))],
            vec![degraded],
        ]
    };
    for (short, long) in unfused().into_iter().zip(unfused()) {
        assert_eq!(bind(short, 200, 20), "fp");
        assert_eq!(bind(long, 1_000, 60), "fp");
    }
}

#[test]
fn hybrid_cursor_rejects_legacy_rank_offset_fingerprint() {
    let owner = OwnerId::new(uuid::Uuid::from_u128(7));
    let entries = [super::RouteFingerprintEntry {
        owner: owner.to_string(),
        space: Some("m".into()),
        wording: Some("needle"),
    }];
    let req = args(SearchMemoriesMode::Hybrid);
    let current_fp = super::fingerprint_from_routes(
        Some("needle"),
        &req,
        None,
        None,
        SearchMode::Hybrid,
        &entries,
        true,
    );
    let base_fp = super::query_fingerprint_from_entries(Some("needle"), &req, None, None, &entries);
    let legacy_2tuple = crate::catalog::cursor::fingerprint(
        &serde_json::to_string(&(&base_fp, 200_u32)).expect("legacy canon"),
    );
    let old_k60 = super::bind_hybrid_window_flag(base_fp, true, 200, 60);
    for old_hybrid_fp in [legacy_2tuple, old_k60] {
        let old_fp = super::bind_stores(
            super::bind_routes(old_hybrid_fp, SearchMode::Hybrid, &entries),
            None,
        );
        let old_cursor = encode_cursor(
            &PageCursor::Plain(ResumePoint::Keyset(SearchCursor::Relevance {
                time_basis: crate::verbs::query::SearchTimeBasis::Created,
                score_bits: (0.5_f32 / 61.0_f32).to_bits(),
                memory_id: MemoryId::new(uuid::Uuid::from_u128(1)),
                seen: 1,
            })),
            &old_fp,
        );
        match decode_cursor(&old_cursor, &current_fp) {
            Err(ToolError::InvalidInput(message)) => {
                assert!(message.contains("does not match this query"), "{message}");
            }
            other => panic!("expected fingerprint mismatch, got {other:?}"),
        }
    }
}

fn hybrid_lane(owner: u128, space: &str) -> OwnerLane {
    let mut lane = lane(owner, Some(space));
    let LaneArm::Semantic { query, wording } = lane.arm else {
        unreachable!("a semantic lane")
    };
    lane.arm = LaneArm::Hybrid { query, wording };
    lane
}

fn worded_lane(owner: u128, space: &str, wording: &str) -> OwnerLane {
    let mut lane = lane(owner, Some(space));
    let LaneArm::Semantic { query, .. } = lane.arm else {
        unreachable!("a semantic lane")
    };
    lane.arm = LaneArm::Semantic {
        query,
        wording: wording.into(),
    };
    lane
}

fn vectored_lane(owner: u128, space: &str, first_coord: f32) -> OwnerLane {
    let mut lane = lane(owner, Some(space));
    let mut values = vec![0.0_f32; 1024];
    values[0] = first_coord;
    lane.arm = LaneArm::Semantic {
        query: crate::SpaceVector::new(
            crate::EmbeddingSpace::new(space, crate::EmbeddingDim::D1024),
            values,
        )
        .expect("1024 wide"),
        wording: "needle".into(),
    };
    lane
}

fn owner_numbers(statements: &[super::Statement]) -> Vec<Vec<u128>> {
    statements
        .iter()
        .map(|statement| {
            statement
                .owners()
                .into_iter()
                .map(|owner| owner.into_inner().as_u128())
                .collect()
        })
        .collect()
}

/// `Proxiima.Search.statementKeys`: Owners with one mode, space, wording and
/// returned query vector run one statement on one scale; a second model,
/// wording, vector or degraded lane is a second statement, and the page merges
/// statements by rank.
#[test]
fn owners_share_a_statement_when_their_arms_agree() {
    use super::SearchRanking::{Rank, Score};
    let cases = [
        (
            vec![lane(3, Some("a")), lane(1, Some("a")), lane(2, Some("a"))],
            vec![vec![1, 2, 3]],
            Score,
        ),
        (
            vec![lane(1, Some("a")), lane(3, Some("b")), lane(2, Some("a"))],
            vec![vec![1, 2], vec![3]],
            Rank,
        ),
        (
            vec![
                hybrid_lane(1, "a"),
                OwnerLane {
                    arm: LaneArm::Degraded,
                    ..lane(2, None)
                },
                hybrid_lane(3, "a"),
            ],
            vec![vec![1, 3], vec![2]],
            Rank,
        ),
        (
            vec![lane(2, None), lane(1, None), lane(3, None)],
            vec![vec![1, 2, 3]],
            Score,
        ),
        (
            // Same embedding space with different query wording splits into
            // two statements and interleaves by rank even if vectors coincide.
            vec![
                worded_lane(1, "a", "Query: needle"),
                worded_lane(2, "a", "needle"),
            ],
            vec![vec![1], vec![2]],
            Rank,
        ),
        (
            // Same embedding space and wording with different query vectors
            // splits into two statements so neither Owner substitutes its
            // vector for the other's.
            vec![vectored_lane(1, "a", 0.9), vectored_lane(2, "a", 0.8)],
            vec![vec![1], vec![2]],
            Rank,
        ),
    ];
    for (lanes, split, ranking) in cases {
        let statements = statements(lanes);
        assert_eq!(owner_numbers(&statements), split);
        assert_eq!(super::ranking_for(&statements), ranking, "{split:?}");
    }
}

/// A route reworded or moved to another model scores on other boundaries, so a
/// cursor of the old wording or model does not continue the new one, whether
/// the search runs one statement (a keyset cursor) or several (a ranked
/// cursor). A lone lexical statement keeps its earlier fingerprint.
/// `Proxiima.Query.cursorBinding`.
#[test]
fn a_cursor_does_not_continue_a_reworded_route() {
    let query_args = args(SearchMemoriesMode::Semantic);
    let fingerprint = |lanes: Vec<OwnerLane>| {
        super::search_fingerprint(Some("needle"), &query_args, None, None, &statements(lanes))
    };
    let after = SearchCursor::Relevance {
        time_basis: crate::verbs::query::SearchTimeBasis::Created,
        score_bits: 0.5_f32.to_bits(),
        memory_id: MemoryId::new(uuid::Uuid::from_u128(10)),
        seen: 1,
    };
    let rejected = |cursor: &PageCursor, old: &str, new: &str| {
        let token = encode_cursor(cursor, old);
        assert_eq!(decode_cursor(&token, old).expect("own cursor"), *cursor);
        assert!(matches!(
            decode_cursor(&token, new),
            Err(ToolError::InvalidInput(message)) if message.contains("does not match this query")
        ));
    };

    let old = fingerprint(vec![worded_lane(1, "a", "needle")]);
    let new = fingerprint(vec![worded_lane(1, "a", "Query: needle")]);
    rejected(&PageCursor::Plain(ResumePoint::Keyset(after)), &old, &new);

    let old = fingerprint(vec![worded_lane(1, "a", "needle"), lane(2, Some("b"))]);
    let new = fingerprint(vec![
        worded_lane(1, "a", "Query: needle"),
        lane(2, Some("b")),
    ]);
    let ranked = PageCursor::Plain(ResumePoint::Ranked(super::RankedCursor {
        lists: vec![super::RankedListCursor {
            owner: lane(1, None).space.owner.to_string(),
            after,
            consumed: 1,
        }],
    }));
    rejected(&ranked, &old, &new);

    // A single-owner vectorless query keeps the legacy base fingerprint.
    let single_lexical_args = args(SearchMemoriesMode::Lexical);
    let single_lexical = statements(vec![lane(1, None)]);
    assert_eq!(
        super::search_fingerprint(
            Some("needle"),
            &single_lexical_args,
            None,
            None,
            &single_lexical
        ),
        super::query_fingerprint(
            Some("needle"),
            &single_lexical_args,
            None,
            None,
            &single_lexical
        ),
    );

    // A grouped multi-owner lexical statement runs one shared candidate window
    // instead of legacy per-owner windows, so a cursor minted with the legacy
    // base fingerprint must be refused.
    let lexical_args = args(SearchMemoriesMode::Lexical);
    let grouped_statements = statements(vec![lane(1, None), lane(2, None)]);
    let legacy_multi_fp = super::query_fingerprint(
        Some("needle"),
        &lexical_args,
        None,
        None,
        &grouped_statements,
    );
    let grouped_multi_fp = super::search_fingerprint(
        Some("needle"),
        &lexical_args,
        None,
        None,
        &grouped_statements,
    );
    assert_ne!(legacy_multi_fp, grouped_multi_fp);
    rejected(
        &PageCursor::Plain(ResumePoint::Keyset(after)),
        &legacy_multi_fp,
        &grouped_multi_fp,
    );
}

/// Continuations reuse page one's exact query vectors and statement layout
/// without re-calling the embedding provider, so valid numeric variation
/// between provider calls never invalidates an unchanged cursor (single-owner
/// or multi-owner split), while route changes still reject the cursor and
/// tampered cursor payloads fail closed.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn continuation_reuses_first_page_query_vectors_despite_provider_variation() {
    use base64::Engine as _;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug)]
    struct DriftingEmbedding {
        model: &'static str,
        base: f32,
        calls: Arc<AtomicUsize>,
    }

    #[derive(Debug)]
    struct WideEmbedding;

    #[async_trait::async_trait]
    impl crate::embedding::EmbeddingClient for WideEmbedding {
        async fn embed(&self, _text: &str) -> Result<Vec<f32>, crate::embedding::LlmError> {
            Ok(vec![0.25; 3072])
        }
        fn model_id(&self) -> &'static str {
            "wide-3072"
        }
        fn dim(&self) -> usize {
            3072
        }
    }

    #[async_trait::async_trait]
    impl crate::embedding::EmbeddingClient for DriftingEmbedding {
        async fn embed(&self, _text: &str) -> Result<Vec<f32>, crate::embedding::LlmError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            let mut vec = vec![self.base; 384];
            // Simulate valid 1-ULP+ numeric variation on every call.
            vec[0] = f32::from_bits(self.base.to_bits() + u32::try_from(n).unwrap_or(0));
            Ok(vec)
        }
        fn model_id(&self) -> &'static str {
            self.model
        }
        fn dim(&self) -> usize {
            384
        }
    }

    let owner_a = lane(1, None).space.owner;
    let owner_b = lane(2, None).space.owner;
    let row =
        |owner: crate::OwnerId, id: u128, score: f32| crate::verbs::query::MemorySearchResult {
            series: uuid::Uuid::nil(),
            is_current: true,
            memory_id: MemoryId::new(uuid::Uuid::from_u128(id)),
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
            score,
            lexical_score: 0.0,
            similarity_score: score,
        };

    // 1. Single-owner semantic search: page 2 reuses page 1's query vector
    //    without calling `embed` again, even though the provider drifts per call.
    let calls_a = Arc::new(AtomicUsize::new(0));
    let read_single = Arc::new(crate::engine::storage_port_tests::ReadOnlyFake {
        search_rows: vec![row(owner_a, 10, 0.9), row(owner_a, 11, 0.8)],
        ..Default::default()
    });
    let router_single = Arc::new(crate::test_fixtures::TestEmbeddingRouter::default());
    router_single.set_owner(
        owner_a,
        Some(
            crate::embedding::BoundEmbeddingClient::bind(Arc::new(DriftingEmbedding {
                model: "m-384",
                base: 0.5,
                calls: calls_a.clone(),
            }))
            .expect("384"),
        ),
    );
    let engine_single = Arc::new(
        crate::Engine::new_or_panic_for_tests(
            crate::SpiiceRegistry::new().freeze_or_panic_for_tests(),
            crate::StoragePorts::rejecting_with_memory_read(read_single.clone()),
        )
        .with_embedding_router(router_single.clone()),
    );
    let authz_a = crate::AuthzContext::for_subject_with_role(
        owner_a.as_user(),
        [],
        crate::AuthPath::HostBearer,
    );
    let make_ctx = |engine: Arc<crate::Engine>, authz: crate::AuthzContext| {
        crate::test_fixtures::tool_ctx_on(
            owner_a,
            authz,
            engine,
            SpiiceServices::default(),
            ToolCaller::new("test", "test", "0"),
        )
    };
    let make_single_req = |cursor: Option<String>| {
        let mut req = args(SearchMemoriesMode::Semantic);
        req.limit = 1;
        req.cursor = cursor;
        req
    };
    let page1 = <super::SearchMemoriesTool as Tool>::call(
        make_ctx(engine_single.clone(), authz_a.clone()),
        make_single_req(None),
    )
    .await
    .expect("single-owner page 1");
    assert_eq!(calls_a.load(Ordering::SeqCst), 1);
    let cursor1 = page1.next_cursor.expect("page 1 emits next_cursor");

    let _page2 = <super::SearchMemoriesTool as Tool>::call(
        make_ctx(engine_single.clone(), authz_a.clone()),
        make_single_req(Some(cursor1.clone())),
    )
    .await
    .expect("single-owner page 2 reuses page 1 query vector");
    assert_eq!(
        calls_a.load(Ordering::SeqCst),
        1,
        "continuation must not re-call the embedding provider"
    );
    {
        let recorded = read_single.searched_vectors.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert_eq!(
            recorded[0].1, recorded[1].1,
            "page 2 must send page 1's exact query vector"
        );
    }

    // Moving Owner A's route to another model still rejects the cursor.
    router_single.set_owner(
        owner_a,
        Some(
            crate::embedding::BoundEmbeddingClient::bind(Arc::new(DriftingEmbedding {
                model: "m-other-384",
                base: 0.5,
                calls: calls_a.clone(),
            }))
            .expect("384"),
        ),
    );
    let moved_err = <super::SearchMemoriesTool as Tool>::call(
        make_ctx(engine_single, authz_a),
        make_single_req(Some(cursor1)),
    )
    .await
    .expect_err("route move must invalidate cursor");
    assert!(
        matches!(moved_err, ToolError::InvalidInput(ref msg) if msg.contains("does not match this query")),
        "expected query mismatch error, got: {moved_err:?}"
    );
    assert_eq!(
        calls_a.load(Ordering::SeqCst),
        1,
        "rejected cursor must not invoke the embedding provider"
    );

    // 2. Two-owner split-vector search: page 2 preserves split statement layout
    //    and each Owner's own page-one vector without re-embedding.
    let calls_split_a = Arc::new(AtomicUsize::new(0));
    let calls_split_b = Arc::new(AtomicUsize::new(0));
    let read_split = Arc::new(crate::engine::storage_port_tests::ReadOnlyFake {
        search_rows: vec![
            row(owner_a, 100, 0.9),
            row(owner_a, 101, 0.8),
            row(owner_b, 200, 0.7),
            row(owner_b, 201, 0.6),
        ],
        ..Default::default()
    });
    let router_split = crate::test_fixtures::TestEmbeddingRouter::default();
    router_split.set_owner(
        owner_a,
        Some(
            crate::embedding::BoundEmbeddingClient::bind(Arc::new(DriftingEmbedding {
                model: "shared-384",
                base: 0.25,
                calls: calls_split_a.clone(),
            }))
            .expect("384"),
        ),
    );
    router_split.set_owner(
        owner_b,
        Some(
            crate::embedding::BoundEmbeddingClient::bind(Arc::new(DriftingEmbedding {
                model: "shared-384",
                base: 0.75,
                calls: calls_split_b.clone(),
            }))
            .expect("384"),
        ),
    );
    let engine_split = search_engine(
        crate::SpiiceRegistry::new(),
        crate::StoragePorts::rejecting_with_memory_read(read_split.clone()),
        router_split,
    );
    let authz_ab = crate::AuthzContext::for_subject_with_role(
        owner_a.as_user(),
        [(owner_b, crate::access::Role::admin())],
        crate::AuthPath::HostBearer,
    );
    let make_split_req = |cursor: Option<String>| {
        let mut req = args(SearchMemoriesMode::Semantic);
        req.spaces = vec!["current".into(), owner_b.into_inner().to_string()];
        req.limit = 2;
        req.cursor = cursor;
        req
    };
    let split_p1 = <super::SearchMemoriesTool as Tool>::call(
        make_ctx(engine_split.clone(), authz_ab.clone()),
        make_split_req(None),
    )
    .await
    .expect("split page 1");
    assert_eq!(split_p1.ranking, super::SearchRanking::Rank);
    assert_eq!(calls_split_a.load(Ordering::SeqCst), 1);
    assert_eq!(calls_split_b.load(Ordering::SeqCst), 1);
    let split_cursor = split_p1.next_cursor.expect("split page 1 next_cursor");

    let split_p2 = <super::SearchMemoriesTool as Tool>::call(
        make_ctx(engine_split.clone(), authz_ab.clone()),
        make_split_req(Some(split_cursor.clone())),
    )
    .await
    .expect("split page 2 reuses page 1 layout and vectors");
    assert_eq!(split_p2.ranking, super::SearchRanking::Rank);
    assert_eq!(calls_split_a.load(Ordering::SeqCst), 1);
    assert_eq!(calls_split_b.load(Ordering::SeqCst), 1);
    {
        let recorded = read_split.searched_vectors.lock().unwrap();
        assert_eq!(recorded.len(), 4, "2 statements on page 1 + 2 on page 2");
        assert_eq!(recorded[0], recorded[2]);
        assert_eq!(recorded[1], recorded[3]);
        let turns = read_split.searched_turns.lock().unwrap();
        assert_eq!(
            *turns,
            recorded[..2],
            "page 1 alone asks for the turns, by the same vectors"
        );
    }

    // 3. A forged/unknown server-side plan handle fails closed even when the
    //    query fingerprint matches (callers cannot supply or alter vectors).
    let raw_decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(split_cursor.as_bytes())
        .expect("cursor base64");
    let mut env: serde_json::Value = serde_json::from_slice(&raw_decoded).expect("cursor json");
    env["c"]["plan"] = serde_json::json!(uuid::Uuid::new_v4());
    let forged = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(&env).expect("re-encode forged cursor"));
    let forged_err = <super::SearchMemoriesTool as Tool>::call(
        make_ctx(engine_split, authz_ab),
        make_split_req(Some(forged)),
    )
    .await
    .expect_err("forged continuation plan handle must fail closed");
    assert!(
        matches!(forged_err, ToolError::InvalidInput(ref msg) if msg.contains("cursor expired or unknown")),
        "expected expired/unknown cursor error, got: {forged_err:?}"
    );

    // 4. Even at 3,072 dimensions, the server-side handle keeps the wire token
    //    tiny (well under a 16 KiB listener request ceiling).
    let wide_read = Arc::new(crate::engine::storage_port_tests::ReadOnlyFake {
        search_rows: vec![row(owner_a, 300, 0.9), row(owner_a, 301, 0.8)],
        ..Default::default()
    });
    let wide_router = crate::test_fixtures::TestEmbeddingRouter::default();
    wide_router.set_owner(
        owner_a,
        Some(crate::embedding::BoundEmbeddingClient::bind(Arc::new(WideEmbedding)).expect("3072")),
    );
    let wide_engine = search_engine(
        crate::SpiiceRegistry::new(),
        crate::StoragePorts::rejecting_with_memory_read(wide_read),
        wide_router,
    );
    let wide_authz = crate::AuthzContext::for_subject_with_role(
        owner_a.as_user(),
        [],
        crate::AuthPath::HostBearer,
    );
    let wide_page1 = <super::SearchMemoriesTool as Tool>::call(
        make_ctx(wide_engine.clone(), wide_authz.clone()),
        make_single_req(None),
    )
    .await
    .expect("wide 3072-dim page 1");
    let wide_cursor = wide_page1.next_cursor.expect("wide cursor");
    assert!(
        wide_cursor.len() < 512,
        "3072-dim continuation cursor must stay compact, got {} bytes",
        wide_cursor.len()
    );
    let _wide_page2 = <super::SearchMemoriesTool as Tool>::call(
        make_ctx(wide_engine, wide_authz),
        make_single_req(Some(wide_cursor)),
    )
    .await
    .expect("wide 3072-dim page 2");
}

/// An embedding client that answers every text with one vector and records
/// the texts it was sent.
#[derive(Debug, Default)]
struct RecordingEmbedding(std::sync::Mutex<Vec<String>>);

#[async_trait::async_trait]
impl crate::embedding::EmbeddingClient for RecordingEmbedding {
    async fn embed(&self, text: &str) -> Result<Vec<f32>, crate::embedding::LlmError> {
        self.0.lock().expect("recording").push(text.to_owned());
        Ok(vec![0.5; 384])
    }
    fn model_id(&self) -> &'static str {
        "recording"
    }
    fn dim(&self) -> usize {
        384
    }
}

/// An engine over `ports` whose router answers `router`'s routes.
fn search_engine(
    registry: crate::SpiiceRegistry,
    ports: crate::StoragePorts,
    router: crate::test_fixtures::TestEmbeddingRouter,
) -> Arc<crate::Engine> {
    Arc::new(
        crate::Engine::new_or_panic_for_tests(registry.freeze_or_panic_for_tests(), ports)
            .with_embedding_router(Arc::new(router)),
    )
}

/// One host client bound for two Owners with two instructions embeds each
/// wording, and the Owners search as two statements merged by rank: one
/// Owner's embedding cannot stand for the other's.
/// `Proxiima.Search.statementKeys`.
#[tokio::test]
async fn one_client_with_two_instructions_embeds_both_wordings() {
    use crate::embedding::{BoundEmbeddingClient, QueryInstruction, QueryInstructions, QueryTask};
    let client = Arc::new(RecordingEmbedding::default());
    let worded = |template: &str| {
        BoundEmbeddingClient::bind(client.clone())
            .expect("384 is a lane")
            .with_query_instructions(QueryInstructions::default().with_instruction(
                QueryTask::DEFAULT,
                QueryInstruction::new(template).expect("template holds the placeholder"),
            ))
    };
    let (first, second) = (lane(1, None).space, lane(2, None).space);
    let router = crate::test_fixtures::TestEmbeddingRouter::default();
    router.set_owner(first.owner, Some(worded("first: {query}")));
    router.set_owner(second.owner, Some(worded("second: {query}")));
    let engine = search_engine(
        crate::SpiiceRegistry::new(),
        crate::StoragePorts::rejecting_for_tests(),
        router,
    );
    let ctx = crate::test_fixtures::tool_ctx_on(
        first.owner,
        crate::AuthzContext::single_owner(&first.owner, crate::AuthPath::HostBearer),
        engine,
        SpiiceServices::default(),
        ToolCaller::new("test", "test", "0"),
    );

    let lanes = super::plan_owner_lanes(
        &ctx,
        SearchMode::Semantic,
        Some("needle"),
        vec![first, second],
    )
    .await
    .expect("both Owners are routed");

    let mut texts = client.0.lock().expect("recording").clone();
    texts.sort();
    assert_eq!(texts, ["first: needle", "second: needle"]);
    let statements = statements(lanes);
    assert_eq!(owner_numbers(&statements), [vec![1], vec![2]]);
    assert_eq!(super::ranking_for(&statements), super::SearchRanking::Rank);
}

/// A non-idempotent one-shot host resolver that moves `from` -> `to` once
/// and fails on any second call, proving `core_search_memories` deduplicates
/// requested Owners before invoking the resolver and never calls it twice.
#[derive(Debug)]
struct MovingResolver {
    from: OwnerId,
    to: OwnerId,
    calls: std::sync::atomic::AtomicUsize,
}

impl crate::authz::OwnerResolver for MovingResolver {
    fn resolve(
        &self,
        _authz: &crate::ShownContext<'_>,
        requested: &OwnerId,
    ) -> Result<OwnerId, crate::ProtocolError> {
        let prior = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if prior == 0 && *requested == self.from {
            Ok(self.to)
        } else {
            Err(crate::ProtocolError::forbidden(
                "resolver must be called once on the deduplicated requested owner",
            ))
        }
    }
}

/// A space whose Owner the host resolves to another Owner is routed,
/// searched and attributed as that Owner: duplicate selectors (`current` and
/// bare UUID) invoke the resolver once, storage reads the resolved Owner,
/// its route embeds the query, and its rows report it under the caller's
/// space key.
#[tokio::test]
async fn a_resolved_owner_is_routed_searched_and_attributed() {
    use crate::embedding::BoundEmbeddingClient;
    let requested = lane(1, None).space.owner;
    let resolved = OwnerId::from(crate::GroupId::new(uuid::Uuid::from_u128(2)));
    let mut registry = crate::SpiiceRegistry::new();
    let moving_resolver = Arc::new(MovingResolver {
        from: requested,
        to: resolved,
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    registry.set_owner_resolver_or_panic_for_tests(moving_resolver.clone());
    let memory_id = MemoryId::new(uuid::Uuid::from_u128(20));
    let read = Arc::new(crate::engine::storage_port_tests::ReadOnlyFake {
        search_rows: vec![crate::verbs::query::MemorySearchResult {
            series: uuid::Uuid::nil(),
            is_current: true,
            memory_id,
            owner_id: resolved,
            writer: crate::WriterAttribution {
                by: uuid::Uuid::from_u128(1),
                via: None,
            },
            kind: crate::verbs::query::EntityKind::Abstraction,
            schema_id: crate::SchemaId::new("core/agent-note-v1".into()),
            created_at: time::OffsetDateTime::UNIX_EPOCH,
            occurred_at: None,
            snippet: String::new(),
            score: 0.5,
            lexical_score: 0.0,
            similarity_score: 0.5,
        }],
        ..Default::default()
    });
    // Only the resolved Owner has a route: routing the requested one fails.
    let client = Arc::new(RecordingEmbedding::default());
    let router = crate::test_fixtures::TestEmbeddingRouter::default();
    router.set_owner(
        resolved,
        Some(BoundEmbeddingClient::bind(client.clone()).expect("384 is a lane")),
    );
    let engine = search_engine(
        registry,
        crate::StoragePorts::rejecting_with_memory_read(read.clone()),
        router,
    );
    let authz = crate::AuthzContext::for_subject_with_role(
        requested.as_user(),
        [(resolved, crate::access::Role::admin())],
        crate::AuthPath::HostBearer,
    );
    let ctx = crate::test_fixtures::tool_ctx_on(
        requested,
        authz,
        engine,
        SpiiceServices::default(),
        ToolCaller::new("test", "test", "0"),
    );
    let mut search = args(SearchMemoriesMode::Semantic);
    search.spaces = vec!["current".into(), requested.into_inner().to_string()];

    let page = <super::SearchMemoriesTool as Tool>::call(ctx, search)
        .await
        .expect("the resolved Owner's rows are attributed");

    assert_eq!(
        moving_resolver
            .calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "duplicate selectors for one requested owner invoke the resolver once"
    );
    assert_eq!(*read.searched.lock().expect("searched"), [vec![resolved]]);
    assert_eq!(*client.0.lock().expect("recording"), ["needle"]);
    let [hit] = page.memories.as_slice() else {
        panic!("one hit: {page:?}")
    };
    assert_eq!(hit.memory, memory_id.into_inner());
    assert_eq!(hit.space, "current");
}

/// Each Owner keeps its own returned query vector: two Owners sharing a model
/// and wording whose clients return different vectors split into separate
/// statements (never substituting one Owner's vector for the other's), stay
/// invariant to `[A, B]` vs `[B, A]` order, and collapse into one statement
/// only when their returned vectors match identically.
/// `Proxiima.Search.statementKeys`.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn owners_keep_their_own_query_vectors_and_group_only_identical_vectors() {
    use crate::embedding::BoundEmbeddingClient;

    #[derive(Debug)]
    struct FixedVecEmbedding {
        first_coord: f32,
    }

    #[async_trait::async_trait]
    impl crate::embedding::EmbeddingClient for FixedVecEmbedding {
        async fn embed(&self, _text: &str) -> Result<Vec<f32>, crate::embedding::LlmError> {
            let second = (1.0 - self.first_coord * self.first_coord).sqrt();
            let mut v = vec![0.0_f32; 384];
            v[0] = self.first_coord;
            v[1] = second;
            Ok(v)
        }

        fn model_id(&self) -> &'static str {
            "shared-384"
        }

        fn dim(&self) -> usize {
            384
        }
    }

    let owner_a = lane(1, None).space.owner;
    let owner_b = lane(2, None).space.owner;
    assert!(owner_a < owner_b);

    let read = Arc::new(crate::engine::storage_port_tests::ReadOnlyFake::default());
    let router = crate::test_fixtures::TestEmbeddingRouter::default();
    router.set_owner(
        owner_a,
        Some(
            BoundEmbeddingClient::bind(Arc::new(FixedVecEmbedding { first_coord: 0.9 }))
                .expect("384 is a lane"),
        ),
    );
    router.set_owner(
        owner_b,
        Some(
            BoundEmbeddingClient::bind(Arc::new(FixedVecEmbedding { first_coord: 0.8 }))
                .expect("384 is a lane"),
        ),
    );
    let engine = search_engine(
        crate::SpiiceRegistry::new(),
        crate::StoragePorts::rejecting_with_memory_read(read.clone()),
        router,
    );
    let authz = crate::AuthzContext::for_subject_with_role(
        owner_a.as_user(),
        [(owner_b, crate::access::Role::admin())],
        crate::AuthPath::HostBearer,
    );
    let ctx = crate::test_fixtures::tool_ctx_on(
        owner_a,
        authz.clone(),
        engine.clone(),
        SpiiceServices::default(),
        ToolCaller::new("test", "test", "0"),
    );

    let ab = statements(
        super::plan_owner_lanes(
            &ctx,
            SearchMode::Semantic,
            Some("needle"),
            vec![lane(1, None).space, lane(2, None).space],
        )
        .await
        .expect("[A, B]"),
    );
    let ba = statements(
        super::plan_owner_lanes(
            &ctx,
            SearchMode::Semantic,
            Some("needle"),
            vec![lane(2, None).space, lane(1, None).space],
        )
        .await
        .expect("[B, A]"),
    );
    assert_eq!(ab.len(), 2, "distinct vectors must not share a statement");
    assert_eq!(ba.len(), 2);
    assert_eq!(super::ranking_for(&ab), super::SearchRanking::Rank);
    assert_eq!(ab[0].owners(), vec![owner_a]);
    assert_eq!(ab[0].arm.semantic().expect("a vec").values()[0], 0.9);
    assert_eq!(ab[1].owners(), vec![owner_b]);
    assert_eq!(ab[1].arm.semantic().expect("b vec").values()[0], 0.8);
    assert_eq!(ba[0].owners(), vec![owner_b]);
    assert_eq!(ba[0].arm.semantic().expect("b vec").values()[0], 0.8);
    assert_eq!(ba[1].owners(), vec![owner_a]);
    assert_eq!(ba[1].arm.semantic().expect("a vec").values()[0], 0.9);

    let query_args = args(SearchMemoriesMode::Semantic);
    assert_eq!(
        super::search_fingerprint(Some("needle"), &query_args, None, None, &ab),
        super::search_fingerprint(Some("needle"), &query_args, None, None, &ba),
        "[A, B] and [B, A] produce the same fingerprint"
    );

    // End-to-end tool call sends each Owner's own vector to storage so adding
    // Owner A never alters Owner B's semantic scores or `min_score` admission.
    let mut search = args(SearchMemoriesMode::Semantic);
    search.spaces = vec!["current".into(), owner_b.into_inner().to_string()];
    let _ = <super::SearchMemoriesTool as Tool>::call(ctx, search)
        .await
        .expect("search succeeds");
    let dispatched = read.searched_vectors.lock().expect("vectors").clone();
    assert_eq!(dispatched.len(), 2);
    let b_dispatched = dispatched
        .iter()
        .find(|(owners, _)| owners.as_slice() == [owner_b])
        .expect("owner B searched independently");
    assert_eq!(
        b_dispatched.1.as_ref().expect("b vector")[0],
        0.8,
        "owner B must be scored with its own query vector"
    );

    // Two distinct per-owner clients returning the identical vector collapse
    // into one statement on one score scale.
    let same_router = crate::test_fixtures::TestEmbeddingRouter::default();
    for owner in [owner_a, owner_b] {
        same_router.set_owner(
            owner,
            Some(
                BoundEmbeddingClient::bind(Arc::new(FixedVecEmbedding { first_coord: 0.9 }))
                    .expect("384 is a lane"),
            ),
        );
    }
    let same_engine = search_engine(
        crate::SpiiceRegistry::new(),
        crate::StoragePorts::rejecting_for_tests(),
        same_router,
    );
    let same_ctx = crate::test_fixtures::tool_ctx_on(
        owner_a,
        authz,
        same_engine,
        SpiiceServices::default(),
        ToolCaller::new("test", "test", "0"),
    );
    let grouped = statements(
        super::plan_owner_lanes(
            &same_ctx,
            SearchMode::Semantic,
            Some("needle"),
            vec![lane(1, None).space, lane(2, None).space],
        )
        .await
        .expect("identical vectors"),
    );
    assert_eq!(grouped.len(), 1, "identical vectors share one statement");
    assert_eq!(super::ranking_for(&grouped), super::SearchRanking::Score);
    assert_eq!(grouped[0].owners(), vec![owner_a, owner_b]);
}

/// Route lookups for multiple Owners overlap concurrently so a slow or
/// stalled HTTP route gateway delays fallback by one timeout instead of N.
#[tokio::test]
async fn route_lookups_for_multiple_owners_run_concurrently() {
    #[derive(Debug)]
    struct BarrierRouter {
        barrier: Arc<tokio::sync::Barrier>,
    }

    #[async_trait::async_trait]
    impl crate::embedding::EmbeddingRouter for BarrierRouter {
        async fn route(
            &self,
            _owner: &OwnerId,
        ) -> Result<crate::embedding::EmbeddingRoute, crate::embedding::EmbeddingRouteError>
        {
            self.barrier.wait().await;
            Ok(crate::embedding::EmbeddingRoute::none())
        }
    }

    let owner_a = lane(1, None).space.owner;
    let owner_b = lane(2, None).space.owner;
    let engine = Arc::new(
        crate::Engine::new_or_panic_for_tests(
            crate::SpiiceRegistry::new().try_freeze().expect("freeze"),
            crate::StoragePorts::rejecting_for_tests(),
        )
        .with_embedding_router(Arc::new(BarrierRouter {
            barrier: Arc::new(tokio::sync::Barrier::new(2)),
        })),
    );
    let ctx = crate::test_fixtures::tool_ctx_on(
        owner_a,
        crate::AuthzContext::for_subject_with_role(
            owner_a.as_user(),
            [(owner_b, crate::access::Role::admin())],
            crate::AuthPath::HostBearer,
        ),
        engine,
        SpiiceServices::default(),
        ToolCaller::new("test", "test", "0"),
    );

    let lanes = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        super::plan_owner_lanes(
            &ctx,
            SearchMode::Hybrid,
            Some("needle"),
            vec![lane(1, None).space, lane(2, None).space],
        ),
    )
    .await
    .expect("concurrent route lookups must pass the two-owner barrier without stalling")
    .expect("hybrid degrades cleanly when routes are absent");
    assert_eq!(lanes.len(), 2);
}

/// A person waits for a search: with a provider that hangs it answers by words
/// after `Proxiima.Embeddings.querySecondsMax`, long before the request timeout
/// of the indexing worker, however many spaces and clients it asks. A vector that
/// came by then counts, and a client whose turn comes later is not asked.
#[tokio::test(start_paused = true)]
async fn a_hanging_provider_holds_a_search_up_for_the_query_timeout() {
    #[derive(Debug)]
    struct Hangs;

    #[async_trait::async_trait]
    impl crate::embedding::EmbeddingClient for Hangs {
        async fn embed(&self, _text: &str) -> Result<Vec<f32>, crate::embedding::LlmError> {
            std::future::pending().await
        }
        fn model_id(&self) -> &'static str {
            "hangs"
        }
        fn dim(&self) -> usize {
            384
        }
    }

    let spaces: Vec<_> = (1..=2 * super::LANE_CONCURRENCY as u128)
        .map(|owner| lane(owner, None).space)
        .collect();
    let router = crate::test_fixtures::TestEmbeddingRouter::default();
    let route = |space: usize, client: Arc<dyn crate::embedding::EmbeddingClient>| {
        let client = crate::embedding::BoundEmbeddingClient::bind(client);
        router.set_owner(spaces[space].owner, Some(client.expect("384 is a lane")));
    };
    let last = spaces.len() - 1;
    let [in_time, late] = [(); 2].map(|()| Arc::new(RecordingEmbedding::default()));
    route(0, in_time);
    (1..last).for_each(|space| route(space, Arc::new(Hangs)));
    route(last, late.clone());
    let engine = crate::Engine::new_or_panic_for_tests(
        crate::SpiiceRegistry::new().try_freeze().expect("freeze"),
        crate::StoragePorts::rejecting_for_tests(),
    )
    .with_embedding_router(Arc::new(router));
    let policy = engine.embedding_runtime_policy();
    assert!(policy.query_timeout() < policy.request_timeout());
    let own = spaces[0].owner;
    let ctx = crate::test_fixtures::tool_ctx_on(
        own,
        crate::AuthzContext::for_subject(own.as_user(), crate::AuthPath::HostBearer),
        Arc::new(engine),
        SpiiceServices::default(),
        ToolCaller::new("test", "test", "0"),
    );
    let asked = tokio::time::Instant::now();
    let lanes = super::plan_owner_lanes(&ctx, SearchMode::Hybrid, Some("needle"), spaces)
        .await
        .expect("a hybrid search does without vectors");
    assert_eq!(asked.elapsed(), policy.query_timeout());
    assert!(matches!(lanes[0].arm, super::LaneArm::Hybrid { .. }));
    let degraded = |lane: &OwnerLane| matches!(lane.arm, super::LaneArm::Degraded);
    assert!(lanes[1..].iter().all(degraded));
    assert!(late.0.lock().expect("recording").is_empty());
}

fn ranked_row(owner: u128, id: u128, score: f32) -> super::RankedMemoryOutput {
    use crate::verbs::query::{EntityKind, MemorySearchResult};
    let space = lane(owner, None).space;
    let memory_id = uuid::Uuid::from_u128(id);
    super::RankedMemoryOutput {
        recency_at: time::OffsetDateTime::UNIX_EPOCH,
        output: super::search_memory_output(
            crate::catalog::core_tools::written_by::Asker::person(1),
            &space,
            MemorySearchResult {
                series: uuid::Uuid::nil(),
                is_current: true,
                memory_id: MemoryId::new(memory_id),
                owner_id: space.owner,
                writer: crate::WriterAttribution {
                    by: uuid::Uuid::from_u128(owner),
                    via: None,
                },
                kind: EntityKind::Fact,
                schema_id: crate::SchemaId::new("core/agent-note-v1".into()),
                created_at: time::OffsetDateTime::UNIX_EPOCH,
                occurred_at: None,
                snippet: String::new(),
                score,
                lexical_score: 0.0,
                similarity_score: score,
            },
            Vec::new(),
            None,
            None,
            None,
        ),
        turn_text: None,
        turns_around: Vec::new(),
    }
}

/// The cursor for a count-limited page whose rows all fit the answer.
fn whole_window(
    window: super::pagination::Window,
) -> (Vec<super::FoundMemory>, bool, Option<String>) {
    let next = window
        .positions
        .token(window.hits.len(), window.more, "fp", None)
        .expect("resumable test window");
    let hits = super::with_copies(window.hits).collect();
    (hits, window.more, next)
}

/// Three Owners on two models page as two lists: the ranked cursor carries
/// one entry per statement, and each statement resumes from its own last row.
#[test]
fn a_ranked_cursor_resumes_each_statement_from_its_own_list() {
    let split = statements(vec![
        lane(1, Some("a")),
        lane(2, Some("a")),
        lane(3, Some("b")),
    ]);
    let ids = |page: &[super::FoundMemory]| -> Vec<u128> {
        page.iter().map(|hit| hit.memory.as_u128()).collect()
    };
    let list = |statement: &super::Statement, position, rows| super::RankedList {
        owner: statement.first_owner(),
        position,
        rows,
    };
    let first = vec![
        list(
            &split[0],
            super::ListPosition::default(),
            vec![
                ranked_row(1, 10, 0.9),
                ranked_row(2, 11, 0.8),
                ranked_row(1, 12, 0.7),
            ],
        ),
        list(
            &split[1],
            super::ListPosition::default(),
            vec![ranked_row(3, 20, 0.2), ranked_row(3, 21, 0.1)],
        ),
    ];
    let (page, has_more, cursor) = whole_window(super::pagination::ranked(
        first,
        super::SearchTimeBasis::Created,
        2,
        false,
    ));
    assert_eq!(
        ids(&page),
        [20, 10],
        "rank 1 of each list, ties to the later id"
    );
    assert!(has_more);
    let cursor = decode_cursor(&cursor.expect("a next page"), "fp").expect("own cursor");
    let PageCursor::Plain(ResumePoint::Ranked(ranked)) = &cursor else {
        panic!("statements on two scales page by rank: {cursor:?}")
    };
    assert_eq!(
        ranked.lists.len(),
        2,
        "one entry per statement, not per Owner"
    );
    let positions = cursor_positions(Some(&cursor), MergeKind::Rank, &split).expect("positions");
    assert_eq!(
        positions.iter().map(|at| at.consumed).collect::<Vec<_>>(),
        [1, 1]
    );
    let second = vec![
        list(
            &split[0],
            positions[0],
            vec![ranked_row(2, 11, 0.8), ranked_row(1, 12, 0.7)],
        ),
        list(&split[1], positions[1], vec![ranked_row(3, 21, 0.1)]),
    ];
    let (page, _, _) = whole_window(super::pagination::ranked(
        second,
        super::SearchTimeBasis::Created,
        2,
        false,
    ));
    assert_eq!(ids(&page), [21, 11], "rank 2 of each list");
}

/// Owners on one scale page as one list: one keyset over every Owner's rows
/// keeps the true score order across Owners on every page.
#[test]
fn one_statement_pages_across_owners_by_score() {
    let rows = || {
        vec![
            ranked_row(1, 10, 0.9),
            ranked_row(3, 30, 0.8),
            ranked_row(2, 20, 0.7),
            ranked_row(1, 11, 0.6),
        ]
    };
    let (page, has_more, cursor) = whole_window(super::pagination::keyset(
        rows(),
        SearchOrder::Relevance,
        super::SearchTimeBasis::Created,
        2,
        false,
        None,
        None,
    ));
    let owners = |page: &[super::FoundMemory]| -> Vec<u128> {
        page.iter().map(|hit| hit.owner.as_u128()).collect()
    };
    assert_eq!(owners(&page), [1, 3]);
    assert!(has_more);
    let cursor = decode_cursor(&cursor.expect("a next page"), "fp").expect("own cursor");
    let after = cursor.keyset().expect("one scale pages by keyset");
    // Storage resumes the one statement after the shared keyset.
    let rest = rows()
        .into_iter()
        .filter(|row| row.output.score < f32::from_bits(after_score(after)))
        .collect();
    let (page, has_more, _) = whole_window(super::pagination::keyset(
        rest,
        SearchOrder::Relevance,
        super::SearchTimeBasis::Created,
        2,
        false,
        None,
        Some(after),
    ));
    assert_eq!(owners(&page), [2, 1]);
    assert!(!has_more);
}

fn after_score(cursor: SearchCursor) -> u32 {
    match cursor {
        SearchCursor::Relevance { score_bits, .. } => score_bits,
        SearchCursor::Recency { .. } => panic!("relevance pages by score"),
    }
}

#[test]
fn a_cursor_of_the_other_merge_kind_is_rejected() {
    let lanes = statements(vec![lane(1, Some("m"))]);
    let keyset = PageCursor::Plain(ResumePoint::Keyset(
        crate::verbs::query::SearchCursor::Relevance {
            time_basis: crate::verbs::query::SearchTimeBasis::Created,
            score_bits: 0.5_f32.to_bits(),
            memory_id: MemoryId::new(uuid::Uuid::from_u128(1)),
            seen: 1,
        },
    ));
    assert!(matches!(
        cursor_positions(Some(&keyset), MergeKind::Rank, &lanes),
        Err(ToolError::InvalidInput(message)) if message.contains("malformed cursor")
    ));
    assert_eq!(
        cursor_positions(Some(&keyset), MergeKind::Keyset, &lanes)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn truncate_body_respects_smaller_caller_cap() {
    assert_eq!(truncate_body("abcdef", 3), ("abc".to_string(), true));
}

/// A search gives the text of what it finds. `include_body` is no longer
/// taught, and a store of an older release that sends it is still answered.
#[test]
fn a_search_gives_bodies_and_teaches_no_switch_for_them() {
    let asked = |args: serde_json::Value| {
        serde_json::from_value::<SearchMemoriesArgs>(args)
            .expect("arguments")
            .include_body
    };
    assert!(asked(serde_json::json!({})));
    assert!(!asked(serde_json::json!({"include_body": false})));
    let schema = serde_json::to_value(schemars::schema_for!(SearchMemoriesArgs)).expect("schema");
    assert!(schema["properties"].get("body_max_chars").is_some());
    assert!(schema["properties"].get("include_body").is_none());
    assert!(<super::SearchMemoriesTool as Tool>::CALLER_RENDERED_FIELDS.contains(&"include_body"));
}

#[test]
fn zero_body_max_chars_is_rejected_not_hydrated_empty() {
    assert!(validate_body_max_chars(Some(0)).is_err());
    assert!(validate_body_max_chars(Some(1)).is_ok());
    assert!(validate_body_max_chars(None).is_ok());
}

#[test]
fn kind_filter_accepts_only_the_wire_spelling() {
    let parse = |kind: &str| {
        serde_json::from_value::<SearchMemoriesArgs>(
            serde_json::json!({"query": "needle", "kind": kind}),
        )
    };
    for kind in MemoryKind::ALL {
        let args = parse(kind.entity_kind().as_str()).expect("the wire spelling parses");
        assert_eq!(args.kind, Some(kind));
    }
    let omitted = serde_json::from_value::<SearchMemoriesArgs>(serde_json::json!({}))
        .expect("an omitted kind lists every search kind");
    assert_eq!(omitted.kind, None);
    let null_kind = serde_json::from_value::<SearchMemoriesArgs>(serde_json::json!({"kind": null}))
        .expect("a null kind lists every search kind");
    assert_eq!(null_kind.kind, None);
    // `Proxiima.Search.goal_is_not_a_search_kind`.
    let goal = parse("Goal").expect_err("a Goal is not a search kind");
    let message = goal.to_string();
    assert!(message.contains("Goal is not a search kind"), "{message}");
    assert!(!message.contains("unknown variant"), "{message}");
    for bad in ["fact", "FACT", "abstraction", "Note"] {
        let refused = parse(bad).expect_err("a word outside the search kinds is refused");
        assert!(
            refused.to_string().contains("unknown variant"),
            "{bad}: {refused}"
        );
    }
}

#[test]
fn search_kind_matches_ledger_vectors() {
    #[derive(serde::Deserialize)]
    struct Vector {
        #[serde(rename = "in")]
        kinds: [crate::EntityKind; 1],
        out: Option<MemoryKind>,
    }
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../../tests/ledger_vectors.json")).unwrap();
    let rows: Vec<Vector> =
        serde_json::from_value(vectors["Proxiima.Search.searchKind"].clone()).unwrap();
    assert_eq!(rows.len(), MemoryKind::ALL.len() + 1);
    for row in rows {
        let parsed = serde_json::from_value::<SearchMemoriesArgs>(
            serde_json::json!({ "kind": row.kinds[0].as_str() }),
        );
        if let Some(kind) = row.out {
            assert_eq!(parsed.expect("search kind").kind, Some(kind));
        } else {
            let message = parsed.expect_err("Goal").to_string();
            assert!(message.contains("Goal is not a search kind"), "{message}");
        }
    }
}

#[test]
fn oversized_space_and_tag_lists_are_rejected() {
    let mut too_many_spaces = args(SearchMemoriesMode::Lexical);
    too_many_spaces.spaces = (0..17)
        .map(|i| uuid::Uuid::from_u128(i).to_string())
        .collect();
    assert!(matches!(
        validate_list_caps(&too_many_spaces),
        Err(ToolError::InvalidInput(message)) if message.contains("16 spaces")
    ));

    let mut too_many_tags = args(SearchMemoriesMode::Lexical);
    too_many_tags.tags = (0..17).map(|i| format!("tag-{i}")).collect();
    assert!(matches!(
        validate_list_caps(&too_many_tags),
        Err(ToolError::InvalidInput(message)) if message.contains("16 tags")
    ));

    // Exactly at the cap passes; the caps bound work, they are not
    // off-by-one traps.
    let mut at_cap = args(SearchMemoriesMode::Lexical);
    at_cap.spaces = (0..16)
        .map(|i| uuid::Uuid::from_u128(i).to_string())
        .collect();
    at_cap.tags = (0..16).map(|i| format!("tag-{i}")).collect();
    assert!(validate_list_caps(&at_cap).is_ok());
}

#[tokio::test]
async fn spaces_dedup_by_resolved_owner_not_raw_key() {
    let subject = crate::UserId::new(uuid::Uuid::now_v7());
    let ctx = crate::catalog::core_tools::memory_spaces::test_ctx::ctx_for(subject, vec![]);
    // `current` and the caller's own bare uuid are two spellings of the
    // same space; a page must not search it twice and return every
    // hit doubled.
    let mut both_spellings = args(SearchMemoriesMode::Lexical);
    both_spellings.spaces = vec!["current".to_string(), subject.into_inner().to_string()];
    let (deduped, _) = super::resolve_search_spaces(&ctx, &both_spellings)
        .await
        .expect("valid spaces");
    assert_eq!(deduped.len(), 1, "one owner, one search");
    assert_eq!(deduped[0].owner, OwnerId::from(subject));

    // Both spellings must also continue each other's cursors: the
    // fingerprint is computed over resolved owners, so after dedup
    // it matches the single-spelling query exactly.
    let mut current = args(SearchMemoriesMode::Lexical);
    current.spaces = vec!["current".to_string()];
    let (single, _) = super::resolve_search_spaces(&ctx, &current)
        .await
        .expect("valid space");
    let lexical = |spaces: Vec<super::ResolvedMemorySpace>| {
        statements(
            spaces
                .into_iter()
                .map(|space| OwnerLane {
                    space,
                    arm: LaneArm::Lexical,
                })
                .collect(),
        )
    };
    let query_args = args(SearchMemoriesMode::Lexical);
    assert_eq!(
        super::query_fingerprint(Some("needle"), &query_args, None, None, &lexical(deduped)),
        super::query_fingerprint(Some("needle"), &query_args, None, None, &lexical(single)),
    );
}

/// A reader of 20 spaces (their own and 19 groups), each holding one memory,
/// an engine whose store answers those rows, and the router that routes
/// every space to one client until a test rewires it.
fn twenty_readable_spaces(
    registry: crate::SpiiceRegistry,
) -> (
    crate::ToolCtx,
    Vec<OwnerId>,
    Arc<crate::test_fixtures::TestEmbeddingRouter>,
) {
    twenty_spaces_with_snippet(registry, "")
}

fn twenty_spaces_with_snippet(
    registry: crate::SpiiceRegistry,
    snippet: &str,
) -> (
    crate::ToolCtx,
    Vec<OwnerId>,
    Arc<crate::test_fixtures::TestEmbeddingRouter>,
) {
    use crate::embedding::BoundEmbeddingClient;
    let subject = crate::UserId::new(uuid::Uuid::now_v7());
    let own = OwnerId::from(subject);
    let groups: Vec<OwnerId> = (1..20)
        .map(|n| OwnerId::from(crate::GroupId::new(uuid::Uuid::from_u128(n))))
        .collect();
    let owners: Vec<OwnerId> = std::iter::once(own).chain(groups.iter().copied()).collect();
    let search_rows = owners
        .iter()
        .enumerate()
        .map(|(n, owner)| crate::verbs::query::MemorySearchResult {
            series: uuid::Uuid::nil(),
            is_current: true,
            memory_id: MemoryId::new(uuid::Uuid::from_u128(1000 + n as u128)),
            owner_id: *owner,
            writer: crate::WriterAttribution {
                by: uuid::Uuid::from_u128(1),
                via: None,
            },
            kind: crate::verbs::query::EntityKind::Abstraction,
            schema_id: crate::SchemaId::new("core/agent-note-v1".into()),
            created_at: time::OffsetDateTime::UNIX_EPOCH,
            occurred_at: None,
            snippet: snippet.to_owned(),
            score: 0.5,
            lexical_score: 0.0,
            similarity_score: 0.5,
        })
        .collect();
    let read = Arc::new(crate::engine::storage_port_tests::ReadOnlyFake {
        search_rows,
        ..Default::default()
    });
    let router = Arc::new(crate::test_fixtures::TestEmbeddingRouter::default());
    router.set_default(
        BoundEmbeddingClient::bind(Arc::new(RecordingEmbedding::default())).expect("384 is a lane"),
    );
    let engine = Arc::new(
        crate::Engine::new_or_panic_for_tests(
            registry.freeze_or_panic_for_tests(),
            crate::StoragePorts::rejecting_with_memory_read(read),
        )
        .with_embedding_router(router.clone()),
    );
    let authz = crate::AuthzContext::for_subject_with_role(
        subject,
        groups
            .iter()
            .map(|group| (*group, crate::access::Role::viewer())),
        crate::AuthPath::HostBearer,
    );
    let ctx = crate::test_fixtures::tool_ctx_on(
        own,
        authz,
        engine,
        SpiiceServices::default(),
        ToolCaller::new("test", "test", "0"),
    );
    (ctx, owners, router)
}

/// The same twenty rows fill a recall, but only a prefix fits the tool's
/// answer. The vector plan must be available even when storage had no more.
#[tokio::test]
async fn a_byte_cut_freezes_the_plan_and_never_limits_recalls_inner_search() {
    use super::recall_question::{NamedGoals, RecallQuestion};
    let (ctx, owners, _) =
        twenty_spaces_with_snippet(crate::SpiiceRegistry::new(), &"🪸".repeat(900));
    let mut request = args(SearchMemoriesMode::Hybrid);
    request.all_spaces = true;
    request.limit = 20;
    request.kind = Some(MemoryKind::Abstraction);
    let search = super::SearchMemoriesTool::call(ctx.clone(), request)
        .await
        .unwrap();
    assert!(!search.memories.is_empty() && search.memories.len() < owners.len());
    let token = search
        .next_cursor
        .expect("byte-limited search has a continuation");
    let Some(PageCursor::Routed(routed)) = super::SEARCH_CURSOR.peek::<PageCursor>(&token) else {
        panic!("routed continuation");
    };
    let ResumePoint::Keyset(key) = routed.resume else {
        panic!("one shared score scale")
    };
    assert_eq!(key.seen() as usize, search.memories.len());
    assert!(
        ctx.engine()
            .search_continuations()
            .peek_search_continuation(routed.plan)
            .await
            .unwrap()
            .is_some()
    );
    let reader = ctx.engine().row_reader(ctx.authz()).await.unwrap();
    let recall = RecallQuestion {
        query: "needle",
        other_words: None,
        kind: Some(MemoryKind::Abstraction),
        limit: 20,
        shows_memories: true,
        goals: NamedGoals::None,
        goals_read: 0,
        space: None,
    }
    .ask(&ctx, &reader)
    .await
    .unwrap();
    assert_eq!(recall.memories.len(), owners.len());
}

/// "Every space" is the engine's set: a recency listing and a lexical and a
/// hybrid search over a reader of 20 spaces answer from all 20, though an
/// explicit `spaces` list stops at 16.
#[tokio::test]
async fn every_space_answers_from_all_twenty_readable_spaces() {
    let (ctx, owners, _router) = twenty_readable_spaces(crate::SpiiceRegistry::new());
    let every = |mut search: SearchMemoriesArgs| {
        search.all_spaces = true;
        search.limit = 50;
        search
    };
    let mut listing = args(SearchMemoriesMode::Lexical);
    listing.query = None;
    listing.mode = None;
    listing.order = Some(SearchOrder::Recency);
    for (what, search) in [
        ("recency listing", listing),
        ("lexical search", args(SearchMemoriesMode::Lexical)),
        ("hybrid search", args(SearchMemoriesMode::Hybrid)),
    ] {
        let page = <super::SearchMemoriesTool as Tool>::call(ctx.clone(), every(search))
            .await
            .unwrap_or_else(|err| panic!("{what}: {err:?}"));
        let answered = answered_owners(&page, owners[0]);
        let mut expected: Vec<_> = owners.iter().map(|owner| owner.into_inner()).collect();
        expected.sort_unstable();
        assert_eq!(answered, expected, "{what} answers from every space");
    }
}

/// "Every space" is the reader's read owners as the reads by id see them: a
/// host's veto on one owner drops that space and the search answers from the
/// rest.
#[tokio::test]
async fn every_space_omits_an_owner_a_host_vetoes() {
    #[derive(Debug)]
    struct VetoOwner(OwnerId);
    impl crate::authz::AuthorizationHook for VetoOwner {
        fn veto(
            &self,
            input: &crate::authz::AuthzInput<'_>,
        ) -> Result<(), crate::authz::AuthzVeto> {
            if *input.resolved == self.0 {
                return Err(crate::authz::AuthzVeto("owner vetoed".into()));
            }
            Ok(())
        }
    }
    let vetoed = OwnerId::from(crate::GroupId::new(uuid::Uuid::from_u128(7)));
    let mut registry = crate::SpiiceRegistry::new();
    registry.add_authorization_hook(Arc::new(VetoOwner(vetoed)));
    let (ctx, owners, _router) = twenty_readable_spaces(registry);
    let mut search = args(SearchMemoriesMode::Lexical);
    search.all_spaces = true;
    search.limit = 50;
    let page = <super::SearchMemoriesTool as Tool>::call(ctx, search)
        .await
        .expect("a veto narrows the spaces, it does not refuse the search");
    let answered = answered_owners(&page, owners[0]);
    let mut expected: Vec<_> = owners
        .iter()
        .filter(|owner| **owner != vetoed)
        .map(|owner| owner.into_inner())
        .collect();
    expected.sort_unstable();
    assert_eq!(answered, expected);
}

/// The owners a page answered the reader `own` from, sorted: a space is its owner.
fn answered_owners(page: &super::SearchMemoriesOutput, own: OwnerId) -> Vec<uuid::Uuid> {
    let owner = |space: &str| match space {
        "current" => own.into_inner(),
        key => key.parse().expect("an owner"),
    };
    let mut answered: Vec<_> = page.memories.iter().map(|hit| owner(&hit.space)).collect();
    answered.sort_unstable();
    answered
}

/// A semantic search over every space leaves out a space without a route,
/// one whose route lookup is refused and one whose route cannot word the
/// query, answers from the other 17, and names the three it left out.
/// `Proxiima.Search.unroutedSemanticSpace`.
#[tokio::test]
async fn every_space_semantic_search_leaves_out_and_names_unrouted_spaces() {
    let (ctx, owners, router) = twenty_readable_spaces(crate::SpiiceRegistry::new());
    let (unrouted, refused, unworded) = (owners[7], owners[8], owners[9]);
    router.set_owner(unrouted, None);
    router.refuse(refused, "no route for this space");
    router.set_owner(unworded, Some(unworded_client()));
    let mut search = args(SearchMemoriesMode::Semantic);
    search.all_spaces = true;
    search.limit = 50;

    let page = <super::SearchMemoriesTool as Tool>::call(ctx, search)
        .await
        .expect("the routed spaces are searched");

    let mut expected: Vec<_> = owners
        .iter()
        .filter(|owner| ![unrouted, refused, unworded].contains(owner))
        .map(|owner| owner.into_inner())
        .collect();
    expected.sort_unstable();
    assert_eq!(answered_owners(&page, owners[0]), expected);
    let mut unsearched = page.unsearched_spaces.clone();
    unsearched.sort_unstable();
    let mut left_out: Vec<_> = [unrouted, refused, unworded]
        .iter()
        .map(|owner| owner.into_inner().to_string())
        .collect();
    left_out.sort_unstable();
    assert_eq!(unsearched, left_out);
}

/// A bound client whose query instruction no query fits under the rendered
/// cap, so its route cannot word any search.
fn unworded_client() -> crate::embedding::BoundEmbeddingClient {
    use crate::embedding::{BoundEmbeddingClient, QueryInstruction, QueryInstructions, QueryTask};
    let oversized = QueryInstruction::new(format!("{}{{query}}", "x".repeat(65_536)))
        .expect("template holds the placeholder");
    BoundEmbeddingClient::bind(Arc::new(RecordingEmbedding::default()))
        .expect("384 is a lane")
        .with_query_instructions(
            QueryInstructions::default().with_instruction(QueryTask::DEFAULT, oversized),
        )
}

/// The spaces a refusal names, sorted.
fn refused_spaces(err: ToolError) -> Vec<String> {
    let ToolError::SpacesUnsearched {
        mut unsearched_spaces,
        provider_failure: None,
    } = err
    else {
        panic!("a refusal naming its spaces: {err:?}")
    };
    unsearched_spaces.sort_unstable();
    unsearched_spaces
}

/// A bound client whose provider fails every query embedding.
fn failing_client() -> crate::embedding::BoundEmbeddingClient {
    #[derive(Debug)]
    struct Failing;

    #[async_trait::async_trait]
    impl crate::embedding::EmbeddingClient for Failing {
        async fn embed(&self, _text: &str) -> Result<Vec<f32>, crate::embedding::LlmError> {
            Err(crate::embedding::LlmError::retryable("provider outage"))
        }
        fn model_id(&self) -> &'static str {
            "failing"
        }
        fn dim(&self) -> usize {
            384
        }
    }
    crate::embedding::BoundEmbeddingClient::bind(Arc::new(Failing)).expect("384 is a lane")
}

/// A semantic search over every space that left one space out for want of a
/// route and then met its provider's failure on the query for the others
/// still names the space it left out, beside the provider's failure.
/// `Proxiima.Search.unroutedSemanticSpace`.
#[tokio::test]
async fn every_space_semantic_search_whose_provider_fails_still_names_the_spaces_it_left_out() {
    let (ctx, owners, router) = twenty_readable_spaces(crate::SpiiceRegistry::new());
    let unrouted = owners[7];
    router.set_owner(unrouted, None);
    for owner in owners.iter().filter(|owner| **owner != unrouted) {
        router.set_owner(*owner, Some(failing_client()));
    }
    let mut search = args(SearchMemoriesMode::Semantic);
    search.all_spaces = true;

    let err = <super::SearchMemoriesTool as Tool>::call(ctx, search)
        .await
        .expect_err("the provider of the searched spaces fails");

    let ToolError::SpacesUnsearched {
        unsearched_spaces,
        provider_failure,
    } = err
    else {
        panic!("a refusal naming the left-out space: {err:?}")
    };
    assert_eq!(unsearched_spaces, [unrouted.into_inner().to_string()]);
    assert_eq!(
        provider_failure.as_deref(),
        Some(super::EMBEDDING_PROVIDER_UNAVAILABLE),
        "the refusal reports the provider's failure"
    );
}

/// A semantic search over every space that can search none is refused, and
/// the refusal names every space: those without a route, one whose route
/// lookup is refused and one whose route cannot word the query.
#[tokio::test]
async fn every_space_semantic_search_without_a_routed_space_is_refused_naming_each() {
    let (ctx, owners, router) = twenty_readable_spaces(crate::SpiiceRegistry::new());
    for owner in &owners {
        router.set_owner(*owner, None);
    }
    router.refuse(owners[8], "no route for this space");
    router.set_owner(owners[9], Some(unworded_client()));
    let mut search = args(SearchMemoriesMode::Semantic);
    search.all_spaces = true;

    let err = <super::SearchMemoriesTool as Tool>::call(ctx, search)
        .await
        .expect_err("no space can be searched");

    let mut every: Vec<String> = std::iter::once("current".to_owned())
        .chain(
            owners[1..]
                .iter()
                .map(|owner| owner.into_inner().to_string()),
        )
        .collect();
    every.sort_unstable();
    assert_eq!(refused_spaces(err), every);
}

/// A named space is searched or refused: a semantic search naming spaces
/// without a usable route is refused naming each, here one without a route
/// and one whose route cannot word the query, though another named space
/// has one.
#[tokio::test]
async fn a_named_space_without_a_route_refuses_a_semantic_search() {
    let (ctx, owners, router) = twenty_readable_spaces(crate::SpiiceRegistry::new());
    let (unrouted, unworded) = (owners[7], owners[9]);
    router.set_owner(unrouted, None);
    router.set_owner(unworded, Some(unworded_client()));
    let named = [unrouted, unworded].map(|owner| owner.into_inner().to_string());
    let mut search = args(SearchMemoriesMode::Semantic);
    search.spaces = std::iter::once("current".to_owned())
        .chain(named.clone())
        .collect();

    let err = <super::SearchMemoriesTool as Tool>::call(ctx, search)
        .await
        .expect_err("a named space is never left out");

    let mut named = named.to_vec();
    named.sort_unstable();
    assert_eq!(refused_spaces(err), named);
}

/// The next page of a semantic search over every space reads the spaces
/// page one searched: a left-out space whose route comes back meanwhile
/// stays left out and named. The store stand-in answers every row of the
/// owners it is asked for, so a searched space's row would show on the
/// next page.
#[tokio::test]
async fn every_space_semantic_pages_stay_on_the_spaces_page_one_searched() {
    use crate::embedding::BoundEmbeddingClient;
    let (ctx, owners, router) = twenty_readable_spaces(crate::SpiiceRegistry::new());
    let unrouted = owners[7];
    router.set_owner(unrouted, None);
    let mut search = args(SearchMemoriesMode::Semantic);
    search.all_spaces = true;
    search.limit = 10;
    let page1 = <super::SearchMemoriesTool as Tool>::call(ctx.clone(), search)
        .await
        .expect("page 1");
    let cursor = page1.next_cursor.clone().expect("page 1 has a next page");

    router.set_owner(
        unrouted,
        Some(
            BoundEmbeddingClient::bind(Arc::new(RecordingEmbedding::default()))
                .expect("384 is a lane"),
        ),
    );
    let mut next = args(SearchMemoriesMode::Semantic);
    next.all_spaces = true;
    next.limit = 50;
    next.cursor = Some(cursor);
    let page2 = <super::SearchMemoriesTool as Tool>::call(ctx, next)
        .await
        .expect("page 2 resumes page 1's plan");

    assert!(!page2.memories.is_empty());
    assert!(
        !answered_owners(&page2, owners[0]).contains(&unrouted.into_inner()),
        "page 2 searched the space page 1 left out"
    );
    let left_out = vec![unrouted.into_inner().to_string()];
    assert_eq!(page1.unsearched_spaces, left_out);
    assert_eq!(page2.unsearched_spaces, left_out);
}

/// The route lookups of a search over 20 spaces overlap, and no more than
/// `LANE_CONCURRENCY` run at once. `Proxiima.Search.laneConcurrency`.
#[tokio::test]
async fn route_lookups_over_twenty_spaces_run_at_most_lane_concurrency_at_once() {
    #[derive(Debug, Default)]
    struct CountingRouter {
        running: AtomicUsize,
        most: AtomicUsize,
    }
    #[async_trait::async_trait]
    impl crate::embedding::EmbeddingRouter for CountingRouter {
        async fn route(
            &self,
            _owner: &OwnerId,
        ) -> Result<crate::embedding::EmbeddingRoute, crate::embedding::EmbeddingRouteError>
        {
            let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
            self.most.fetch_max(now, Ordering::SeqCst);
            tokio::task::yield_now().await;
            self.running.fetch_sub(1, Ordering::SeqCst);
            Ok(crate::embedding::EmbeddingRoute::none())
        }
    }
    let router = Arc::new(CountingRouter::default());
    let subject = crate::UserId::new(uuid::Uuid::now_v7());
    let own = OwnerId::from(subject);
    let groups: Vec<OwnerId> = (1..20)
        .map(|n| OwnerId::from(crate::GroupId::new(uuid::Uuid::from_u128(n))))
        .collect();
    let engine = Arc::new(
        crate::Engine::new_or_panic_for_tests(
            crate::SpiiceRegistry::new().try_freeze().expect("freeze"),
            crate::StoragePorts::rejecting_for_tests(),
        )
        .with_embedding_router(router.clone()),
    );
    let ctx = crate::test_fixtures::tool_ctx_on(
        own,
        crate::AuthzContext::for_subject_with_role(
            subject,
            groups
                .iter()
                .map(|group| (*group, crate::access::Role::viewer())),
            crate::AuthPath::HostBearer,
        ),
        engine,
        SpiiceServices::default(),
        ToolCaller::new("test", "test", "0"),
    );
    let spaces = std::iter::once(own)
        .chain(groups)
        .map(|owner| super::ResolvedMemorySpace {
            key: owner.to_string(),
            label: String::new(),
            owner,
        })
        .collect();
    let lanes = super::plan_owner_lanes(&ctx, SearchMode::Hybrid, Some("needle"), spaces)
        .await
        .expect("hybrid degrades cleanly when routes are absent");
    assert_eq!(lanes.len(), 20);
    assert_eq!(
        router.most.load(Ordering::SeqCst),
        super::LANE_CONCURRENCY,
        "route lookups overlap, up to the bound"
    );
}

/// A `spaces` list names spaces and `all_spaces` names none: both at once is
/// a contradiction, refused before any space is read.
#[test]
fn all_spaces_with_a_spaces_list_is_refused() {
    let mut both = args(SearchMemoriesMode::Lexical);
    both.all_spaces = true;
    both.spaces = vec!["current".into()];
    assert!(matches!(
        validate_list_caps(&both),
        Err(ToolError::InvalidInput(message)) if message.contains("all_spaces")
    ));
}

/// Per-space work runs `LANE_CONCURRENCY` at a time and answers in order.
/// `Proxiima.Search.laneConcurrency`.
#[tokio::test]
async fn per_space_work_is_bounded_and_keeps_its_order() {
    let running = Arc::new(AtomicUsize::new(0));
    let most = Arc::new(AtomicUsize::new(0));
    let answered = super::per_space(
        (0..20_usize)
            .map(|n| {
                let (running, most) = (running.clone(), most.clone());
                async move {
                    let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                    most.fetch_max(now, Ordering::SeqCst);
                    tokio::task::yield_now().await;
                    running.fetch_sub(1, Ordering::SeqCst);
                    n
                }
            })
            .collect::<Vec<_>>(),
    )
    .await;
    assert_eq!(answered, (0..20).collect::<Vec<_>>());
    assert_eq!(most.load(Ordering::SeqCst), super::LANE_CONCURRENCY);
}

mod relevance_depth {
    use super::super::{
        ListPosition, Page, RankedList, RankedMemoryOutput, SearchMemoriesOutput,
        SearchReadRequest, SearchTimeBasis, answer::Plan, pagination,
    };
    use super::other_stores::{assert_bounded, local_turn, page_from, scoped_ctx};
    use super::{
        MemoryId, MergeKind, SearchCursor, SearchMemoriesMode, SearchMode, SearchOrder, args,
        cursor_positions, decode_cursor, lane, ranked_row, statements,
    };
    use crate::verbs::query::{
        MAX_RELEVANCE_SEARCH_DEPTH as MAX, MemorySearchRequest, MemorySearchScope,
    };
    use uuid::Uuid;

    fn position(seen: u32) -> SearchCursor {
        SearchCursor::Relevance {
            time_basis: SearchTimeBasis::Created,
            score_bits: 0.75_f32.to_bits(),
            memory_id: MemoryId::new(Uuid::from_u128(99)),
            seen,
        }
    }

    fn from_depth(
        merge: MergeKind,
        seen: u32,
        rows: Vec<RankedMemoryOutput>,
        limit: usize,
        more: bool,
    ) -> Page {
        let clock = SearchTimeBasis::Created;
        let window = match merge {
            MergeKind::Keyset => pagination::keyset(
                rows,
                SearchOrder::Relevance,
                clock,
                limit,
                more,
                None,
                Some(position(seen)),
            ),
            MergeKind::Rank => {
                let list = |owner, consumed, rows| RankedList {
                    owner: lane(owner, None).space.owner,
                    position: ListPosition {
                        after: Some(position(consumed)),
                        consumed,
                    },
                    rows,
                };
                // The second statement has already consumed MAX. Its
                // position must stay intact while the first one advances.
                pagination::ranked(
                    vec![list(1, seen, rows), list(2, MAX, Vec::new())],
                    clock,
                    limit,
                    more,
                )
            }
        };
        let mut page = page_from(window);
        if merge == MergeKind::Rank {
            page.local.as_mut().unwrap().plan = Some(Plan::Existing(Uuid::now_v7()));
        }
        page
    }

    // The engine validates the cursor before the empty owner set can
    // short-circuit storage. This uses the same admission as a real search.
    async fn admit(ctx: &crate::ToolCtx, after: SearchCursor) -> Result<(), crate::ProtocolError> {
        let mut search = MemorySearchRequest::matching(
            MemorySearchScope::Owners(Vec::new()),
            "needle".into(),
            SearchMode::Lexical,
            2,
        );
        search.order = after.order();
        search.time_basis = SearchTimeBasis::Created;
        search.after = Some(after);
        ctx.engine()
            .search(
                ctx.authz(),
                &SearchReadRequest {
                    search,
                    include_body: true,
                    neighbor_edges: crate::NeighborEdges::None,
                },
            )
            .await
            .map(|_| ())
    }

    async fn replay(
        ctx: &crate::ToolCtx,
        answer: &SearchMemoriesOutput,
        merge: MergeKind,
    ) -> Vec<ListPosition> {
        assert_bounded(answer);
        let Some(token) = &answer.next_cursor else {
            return Vec::new();
        };
        let cursor = decode_cursor(token, "binding").unwrap();
        let lanes = match merge {
            MergeKind::Keyset => vec![lane(1, None)],
            MergeKind::Rank => vec![lane(1, Some("a")), lane(2, Some("b"))],
        };
        let positions = cursor_positions(Some(&cursor), merge, &statements(lanes)).unwrap();
        for list in &positions {
            admit(ctx, list.after.unwrap())
                .await
                .expect("every issued position must be admissible");
        }
        positions
    }

    fn big(id: u128) -> RankedMemoryOutput {
        let mut row = ranked_row(1, id, 0.6);
        row.output.body = Some("🌊".repeat(6000));
        row.output.body_truncated = false;
        row
    }

    async fn last_bodies(merge: MergeKind) {
        let ctx = scoped_ctx(true);
        let mut request = args(SearchMemoriesMode::Lexical);
        request.include_body = true;
        request.limit = 2;
        let page = from_depth(merge, MAX, vec![big(2), big(1)], 2, false);
        let answer = page.answer(&ctx, &request).await.unwrap();
        assert!(replay(&ctx, &answer, merge).await.is_empty());
        assert_eq!(answer.memories.len(), 2);
        for (row, id) in answer.memories.iter().zip([2, 1]) {
            assert_eq!(row.memory.as_u128(), id);
            assert_eq!(row.body_truncated, Some(true));
            let body = row.body.as_deref().unwrap();
            assert!(!body.is_empty() && "🌊".repeat(6000).starts_with(body));
            assert_eq!(row.uri, Some(format!("proxiima://memory/{}", row.memory)));
        }
        let advice = answer.omitted.join(" ");
        assert!(advice.contains("body_truncated") && advice.contains("uri"));
        assert!(!advice.contains("depth") && !advice.contains("next_cursor"));
    }

    #[tokio::test]
    async fn the_last_keyset_page_keeps_both_versions_by_shortening_bodies() {
        last_bodies(MergeKind::Keyset).await;
    }

    #[tokio::test]
    async fn the_last_ranked_page_keeps_both_versions_by_shortening_bodies() {
        last_bodies(MergeKind::Rank).await;
    }

    #[tokio::test]
    async fn byte_and_count_cuts_can_resume_at_the_last_admitted_position() {
        let ctx = scoped_ctx(true);
        let mut request = args(SearchMemoriesMode::Lexical);
        request.limit = 2;
        for merge in [MergeKind::Keyset, MergeKind::Rank] {
            for by_bytes in [false, true] {
                request.include_body = by_bytes;
                let rows = if by_bytes {
                    vec![big(2), big(1)]
                } else {
                    vec![ranked_row(1, 2, 0.6), ranked_row(1, 1, 0.5)]
                };
                let page = from_depth(merge, MAX - 1, rows, 2, !by_bytes);
                let answer = page.answer(&ctx, &request).await.unwrap();
                let positions = replay(&ctx, &answer, merge).await;
                assert_eq!(answer.memories.len(), 1);
                assert_eq!(answer.memories[0].memory.as_u128(), 2);
                assert!(answer.omitted.join(" ").contains("next_cursor"));
                assert!(
                    matches!(positions[0].after, Some(SearchCursor::Relevance {seen: MAX, memory_id, score_bits, ..})
                    if memory_id.into_inner().as_u128() == 2 && score_bits == 0.6_f32.to_bits())
                );
                if merge == MergeKind::Rank {
                    assert_eq!(positions[1].after, Some(position(MAX)));
                }
            }
        }
    }

    #[tokio::test]
    async fn a_depth_stop_names_the_omission_instead_of_sending_a_rejected_cursor() {
        let ctx = scoped_ctx(false);
        let mut request = args(SearchMemoriesMode::Lexical);
        request.schema_id = Some("core/utterance-v1".into());
        request.limit = 2;
        for merge in [MergeKind::Keyset, MergeKind::Rank] {
            for by_bytes in [false, true] {
                let rows = [2, 1].map(|id| {
                    let mut row = local_turn(id, &format!("needle {id}"));
                    if by_bytes {
                        row.output.turn.as_mut().unwrap().conversation_id = "🌊".repeat(5000);
                    }
                    row
                });
                let page = from_depth(merge, MAX, rows.into(), 2, !by_bytes);
                let answer = page.answer(&ctx, &request).await.unwrap();
                assert!(replay(&ctx, &answer, merge).await.is_empty());
                assert_eq!(answer.memories.len(), if by_bytes { 1 } else { 2 });
                assert_eq!(answer.memories[0].memory.as_u128(), 2);
                assert!(
                    !serde_json::to_string(&answer)
                        .unwrap()
                        .contains("proxiima://")
                );
                let advice = answer.omitted.join(" ");
                assert!(advice.contains("relevance") && advice.contains("depth"));
                assert!(advice.contains("without") && advice.contains("order=recency"));
                assert!(!advice.contains("next_cursor"));
            }
        }
    }

    #[tokio::test]
    async fn a_depth_stop_keeps_the_requested_bodies_after_a_row_is_cut() {
        let ctx = scoped_ctx(false);
        let mut request = args(SearchMemoriesMode::Lexical);
        request.include_body = true;
        request.limit = 3;
        request.schema_id = Some("core/utterance-v1".into());
        let text = |id| format!("{} tail {id}", "海".repeat(1000));
        for merge in [MergeKind::Keyset, MergeKind::Rank] {
            // Three conversation IDs cannot fit together. Two fit even
            // with both full bodies, after the last row is removed.
            let rows = [3, 2, 1].map(|id| {
                let mut row = local_turn(id, "needle");
                row.output.turn.as_mut().unwrap().conversation_id = "x".repeat(11_000);
                row.output.body = Some(text(id));
                row.output.body_truncated = false;
                row
            });
            let page = from_depth(merge, MAX, rows.into(), 3, false);
            let answer = page.answer(&ctx, &request).await.unwrap();
            assert!(replay(&ctx, &answer, merge).await.is_empty());
            assert_eq!(answer.memories.len(), 2);
            for (hit, id) in answer.memories.iter().zip([3, 2]) {
                assert_eq!(hit.memory.as_u128(), id);
                assert_eq!(hit.body.as_ref(), Some(&text(id)));
                assert_eq!(hit.body_truncated, None);
                assert!(hit.uri.is_none());
            }
            let advice = answer.omitted.join(" ");
            assert!(advice.contains("depth") && !advice.contains("body_truncated"));
        }
    }

    #[tokio::test]
    async fn the_depth_bound_is_inclusive_and_applies_only_to_relevance() {
        let ctx = scoped_ctx(true);
        admit(&ctx, position(MAX)).await.unwrap();
        let error = admit(&ctx, position(MAX + 1)).await.unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::InvalidArgument);
        assert!(error.to_string().contains("depth"));
        let mut request = args(SearchMemoriesMode::Lexical);
        request.order = Some(SearchOrder::Recency);
        let prior = SearchCursor::Recency {
            time_basis: request.time_basis,
            recency_at: time::OffsetDateTime::UNIX_EPOCH,
            memory_id: MemoryId::new(Uuid::from_u128(3)),
            seen: MAX,
        };
        let page = page_from(pagination::keyset(
            vec![ranked_row(1, 2, 0.6), ranked_row(1, 1, 0.5)],
            request.order(),
            request.time_basis,
            1,
            false,
            None,
            Some(prior),
        ));
        let answer = page.answer(&ctx, &request).await.unwrap();
        let positions = replay(&ctx, &answer, MergeKind::Keyset).await;
        assert_eq!(positions[0].after.unwrap().seen(), MAX + 1);
    }
}

mod other_stores {
    use std::sync::Arc;

    use futures::future::BoxFuture;

    use super::super::{
        FoundMemory, Listed, MemoryKind, OnlyPage, Page, SearchMemoriesMode, SearchMemoriesOutput,
        SearchMemoriesSupersession, SearchMemoriesTool, SearchRanking, StoredTurn, Turn,
        UnansweredStore, merge_copies, merge_store_hits,
    };
    use crate::catalog::core_tools::memory_spaces::ResolvedMemorySpace;
    use crate::storage_ports::other_stores::{
        OtherStores, OtherStoresError, OtherStoresService, RemoteBody, RemoteEdge,
        RemoteEdgeTarget, RemoteHit, RemoteRead, RemoteSearch, RemoteSearchResult, StoreCaller,
        StoreInfo,
    };
    use crate::verbs::query::{EntityKind, SearchMode, SearchOrder, SupersessionStatus, TagMatch};
    use crate::{Tool, ToolError};

    fn local_hit() -> FoundMemory {
        let memory_id = crate::new_memory_uuid(0);
        FoundMemory {
            turn: None,
            next_turn: None,
            person_reply: None,
            replies_to: None,
            why: None,
            series: uuid::Uuid::nil(),
            is_current: true,
            memory: memory_id,
            space: "current".into(),
            owner: uuid::Uuid::from_u128(4),
            written_by: None,
            by: uuid::Uuid::from_u128(10),
            via: None,
            kind: crate::EntityKind::Fact,
            schema_id: "core/agent-note-v1".into(),
            created_at: time::OffsetDateTime::UNIX_EPOCH,
            occurred_at: Some(time::OffsetDateTime::UNIX_EPOCH),
            snippet: String::new(),
            title: None,
            score: 1.0,
            lexical_score: 1.0,
            similarity_score: 0.0,
            tags: Vec::new(),
            body: None,
            body_truncated: false,
            store: None,
            citation: None,
            copies: Vec::new(),
        }
    }

    /// Two questions' rows stand in turn, the first one's first. What both found
    /// stands once at its better place, by its newer version where one came between
    /// the two reads.
    #[test]
    fn the_rows_of_two_questions_stand_in_turn() {
        let page = |rows: &[(u128, u128)], has_more| {
            let hit = |&(series, memory)| {
                Listed::new(FoundMemory {
                    series: uuid::Uuid::from_u128(series),
                    memory: uuid::Uuid::from_u128(memory),
                    ..local_hit()
                })
            };
            let hits = rows.iter().map(hit).collect();
            OnlyPage { hits, has_more }
        };
        let own = [(1, 1), (2, 2), (3, 3)];
        let other = [(4, 4), (1, 1), (3, 30), (5, 5), (6, 6)];
        for (own, other, joint) in [
            (&own[..], &other[..], &[1, 4, 2, 30, 5, 6][..]),
            (&other, &own, &[4, 1, 2, 30, 5, 6]),
            (&own, &[], &[1, 2, 3]),
        ] {
            for more in [[false, false], [true, false], [false, true]] {
                let found = page(own, more[0]).in_turn_with(page(other, more[1]));
                let memories = found.hits.iter().map(|hit| hit.shown().memory.as_u128());
                assert_eq!(memories.collect::<Vec<_>>(), joint);
                assert_eq!(found.has_more, more.contains(&true));
            }
        }
    }

    /// Each wording can find another copy of a message: the entry names both, and
    /// stands where the first one does.
    #[test]
    fn two_questions_put_their_copies_of_a_message_together() {
        let page = |rows: &[(u128, &str)]| {
            let hit = |&(memory, conversation): &(u128, &str)| {
                let memory = uuid::Uuid::from_u128(memory);
                let shown = FoundMemory {
                    series: memory,
                    memory,
                    ..local_hit()
                };
                let turn = Turn {
                    speaker: crate::Speaker::User,
                    conversation_id: conversation.into(),
                    tool: Some("Codex".into()),
                    said_at: Some(time::OffsetDateTime::UNIX_EPOCH),
                };
                Listed::turn(
                    shown,
                    StoredTurn {
                        memory,
                        owner: crate::OwnerId::new(uuid::Uuid::from_u128(4)),
                        turn,
                        text: "Ana keeps the keys".into(),
                        around: Vec::new(),
                    },
                )
            };
            OnlyPage {
                hits: rows.iter().map(hit).collect(),
                has_more: false,
            }
        };
        let own = page(&[(2, "codex/b")]);
        let joint = own.in_turn_with(page(&[(3, "codex/c"), (1, "codex/a"), (2, "codex/b")]));
        let mut messages = merge_copies(joint.hits);
        assert_eq!(messages.len(), 1);
        let (shown, copies) = messages.remove(0).into_parts();
        assert_eq!(shown.memory.as_u128(), 1, "the one stored first");
        let copies = copies.iter().map(|copy| copy.memory.as_u128());
        assert_eq!(copies.collect::<Vec<_>>(), [2, 3]);
    }

    /// The three scores, long and tiny ones too, read back near the ones held.
    #[test]
    fn a_hit_writes_its_scores_in_three_digits() {
        let wire = super::wire(FoundMemory {
            score: 0.75 / 21.0,
            lexical_score: 0.000_012_345_67,
            similarity_score: 0.876_543_2,
            ..local_hit()
        });
        assert_eq!(wire["score"].to_string(), "0.0357");
        assert_eq!(wire["lexical_score"].as_f64(), Some(0.000_012_3));
        assert_eq!(wire["similarity_score"].to_string(), "0.877");
        assert_eq!(super::wire(local_hit())["score"], 1.0);
    }

    /// What one field of a hit says no other one repeats, and what says nothing is
    /// absent.
    #[test]
    fn a_hit_says_each_thing_once() {
        let own = uuid::Uuid::from_u128(4);
        let noted = FoundMemory {
            by: own,
            title: Some("Keys".into()),
            snippet: "Keys Ana keeps the ke".into(),
            body: Some("Ana  keeps the keys.".into()),
            ..local_hit()
        };
        let names = |hit: &serde_json::Value| -> Vec<String> {
            let hit = hit.as_object().expect("a hit");
            let mut names: Vec<_> = hit.keys().cloned().collect();
            names.sort_unstable();
            names
        };
        let said = super::wire(noted);
        let of_every_hit = ["created_at", "kind", "lexical_score", "memory", "schema_id"];
        let of_every_hit = [&of_every_hit[..], &["score", "similarity_score", "space"]].concat();
        let with = |more: &[&'static str]| {
            let mut names = [&of_every_hit[..], more].concat();
            names.sort_unstable();
            names
        };
        assert_eq!(names(&said), with(&["body", "title"]));
        // The searched text of a note ends with its tags.
        let tagged = super::wire(FoundMemory {
            by: own,
            title: Some("Keys".into()),
            snippet: "Keys Ana keeps them home".into(),
            body: Some("Ana keeps them".into()),
            tags: vec!["home".into()],
            ..local_hit()
        });
        assert_eq!(names(&tagged), with(&["body", "tags", "title"]));
        // They do not follow the words of a cut body, or of none.
        for body in [Some("Ana keeps".into()), None] {
            let cut = super::wire(FoundMemory {
                title: Some("Keys".into()),
                snippet: format!("Keys {}no", body.as_ref().map_or("", |_| "Ana keeps ")),
                body_truncated: body.is_some(),
                body,
                tags: vec!["notes".into()],
                ..local_hit()
            });
            assert!(
                cut["snippet"]
                    .as_str()
                    .expect("said here alone")
                    .ends_with("no")
            );
        }
        // The title of a decision is the start of its body.
        let decided = super::wire(FoundMemory {
            by: own,
            title: Some("a".repeat(240)),
            snippet: format!("{} more", "a".repeat(240)),
            body: Some(format!("{} more words", "a".repeat(240))),
            ..local_hit()
        });
        assert_eq!(names(&decided), with(&["body", "title"]));

        // Without its body a note is its title and the start of its text.
        let read = |snippet: &str| {
            super::wire(FoundMemory {
                by: own,
                title: Some("Keys".into()),
                snippet: snippet.into(),
                ..local_hit()
            })
        };
        let said = read("Keys Ana keeps the keys.");
        assert_eq!(names(&said), with(&["snippet", "title"]));
        assert_eq!(said["snippet"], "Ana keeps the keys.");
        assert_eq!(names(&read("Keys")), with(&["title"]));
        assert_eq!(read("Keysmith")["snippet"], "Keysmith", "another word");

        // A turn begins with its title, and it was said when it happened.
        let said_at = time::OffsetDateTime::UNIX_EPOCH + time::Duration::DAY;
        let turn = |said_at| Turn {
            speaker: crate::Speaker::User,
            conversation_id: "codex/a".into(),
            tool: Some("Codex".into()),
            said_at,
        };
        let turn = |at| FoundMemory {
            by: own,
            title: Some("Ana keeps…".into()),
            snippet: "Ana keeps the keys.".into(),
            occurred_at: Some(said_at),
            turn: Some(turn(at)),
            ..local_hit()
        };
        let said = super::wire(turn(Some(said_at)));
        assert_eq!(names(&said), with(&["snippet", "turn"]));
        let said = super::wire(turn(None));
        assert_eq!(names(&said), with(&["occurred_at", "snippet", "turn"]));

        // Half a millisecond before 1970 is not the first instant of it.
        let said = super::wire(FoundMemory {
            by: own,
            created_at: time::OffsetDateTime::UNIX_EPOCH,
            occurred_at: Some(time::OffsetDateTime::UNIX_EPOCH - time::Duration::microseconds(500)),
            ..local_hit()
        });
        assert_eq!(names(&said), with(&["occurred_at"]));
    }

    /// Where another field does not say it, a hit does.
    #[test]
    fn a_hit_says_what_no_other_field_does() {
        let versions = |asked| {
            let hit = FoundMemory {
                title: Some("Keys".into()),
                snippet: "Keys Ana keeps the keys".into(),
                body: Some("Ana keeps the".into()),
                body_truncated: true,
                tags: vec!["home".into()],
                is_current: false,
                ..local_hit()
            };
            serde_json::to_value(hit.said_once(asked)).expect("wire output")
        };
        let hit = versions(SearchMemoriesSupersession::All);
        assert_eq!(
            hit["snippet"], "Ana keeps the keys",
            "more than the cut body"
        );
        assert_eq!(hit["title"], "Keys");
        assert_eq!(hit["body_truncated"], true);
        assert_eq!(hit["tags"], serde_json::json!(["home"]));
        assert_eq!(hit["by"], serde_json::json!(uuid::Uuid::from_u128(10)));
        assert_eq!(hit["series"], serde_json::json!(uuid::Uuid::nil()));
        assert_eq!(hit["is_current"], false);
        let hit = versions(SearchMemoriesSupersession::HeadsOnly);
        assert_eq!((hit.get("series"), hit.get("is_current")), (None, None));
    }

    fn local_reference(source: uuid::Uuid, target: uuid::Uuid) -> crate::Edge {
        let endpoint = |id| crate::EdgeEndpoint::memory(MemoryKind::Fact, crate::MemoryId::new(id));
        crate::Edge {
            source: endpoint(source),
            target: crate::EdgeTargetProjection::visible(endpoint(target)),
            kind: crate::EdgeKind::Reference,
            created_at: time::OffsetDateTime::UNIX_EPOCH,
        }
    }

    fn remote_hit(store: u16) -> RemoteHit {
        RemoteHit::fixture(crate::new_memory_uuid(store))
    }

    /// A turn of another store, with `copies` that its store joined.
    fn remote_turn(store: u16, copies: usize) -> RemoteHit {
        RemoteHit {
            schema_id: "core/utterance-v1".into(),
            turn: Some(crate::catalog::core_tools::turn::Turn {
                speaker: crate::Speaker::User,
                conversation_id: "codex/far".into(),
                tool: Some("codex".into()),
                said_at: None,
            }),
            copies: (0..copies)
                .map(|fork| crate::catalog::core_tools::turn::TurnCopy {
                    memory: crate::new_memory_uuid(store),
                    conversation_id: format!("codex/fork-{fork}"),
                })
                .collect(),
            ..remote_hit(store)
        }
    }

    fn page_of(output: SearchMemoriesOutput, memories: Vec<FoundMemory>) -> Page {
        Page {
            asker: crate::catalog::core_tools::written_by::Asker::person(1),
            local: None,
            omitted_remote: super::super::answer::RemoteOmissions::default(),
            edges: super::super::StoreEdges::default(),
            memories: memories.into_iter().map(super::super::Hit::new).collect(),
            turns: None,
            output,
        }
    }

    fn remote_request(limit: u32, order: SearchOrder) -> RemoteSearch {
        RemoteSearch {
            query: Some("needle".into()),
            spaces: Vec::new(),
            limit,
            kind: None,
            schema_id: None,
            exclude_schema_ids: Vec::new(),
            tags: Vec::new(),
            tag_match: TagMatch::Any,
            mode: SearchMode::Lexical,
            time_basis: super::super::SearchTimeBasis::Observed,
            since: None,
            until: None,
            order,
            supersession: SupersessionStatus::HeadsOnly,
            min_score: None,
            semantic_weight: None,
            include_body: false,
            body_max_chars: crate::MAX_TEXT_CAP_CHARS,
            neighbor_edges: crate::NeighborEdges::None,
        }
    }

    #[test]
    fn the_merged_page_is_cut_to_the_limit() {
        let local: Vec<_> = (0..3).map(|_| local_hit()).collect();
        let wiki: Vec<_> = (0..3).map(|_| remote_hit(1)).collect();
        let crm: Vec<_> = (0..3).map(|_| remote_hit(2)).collect();
        let expected = [
            local[0].memory,
            wiki[0].handle,
            crm[0].handle,
            local[1].memory,
        ];
        let mut page = page_of(
            SearchMemoriesOutput {
                mode: Some(SearchMode::Lexical),
                degraded_to_lexical: false,
                ranking: SearchRanking::Score,
                memories: Vec::new(),
                conversations: None,
                neighbor_edges: Vec::new(),
                next_cursor: None,
                has_more: false,
                unanswered: None,
                inventory_unanswered: None,
                unsearched_spaces: Vec::new(),
                omitted: Vec::new(),
            },
            local,
        );
        merge_store_hits(
            &mut page,
            vec![
                (
                    1,
                    RemoteSearchResult {
                        hits: wiki,
                        degraded_to_lexical: false,
                        neighbor_edges: Vec::new(),
                    },
                ),
                (
                    2,
                    RemoteSearchResult {
                        hits: crm,
                        degraded_to_lexical: false,
                        neighbor_edges: Vec::new(),
                    },
                ),
            ],
            &remote_request(4, SearchOrder::Relevance),
            0,
        );
        let output = page
            .said_once(SearchMemoriesSupersession::HeadsOnly)
            .finish();
        let order: Vec<_> = output.memories.iter().map(|hit| hit.memory).collect();
        // Rank 0 of every list, then rank 1 of the first: RRF, cut at 4.
        assert_eq!(order, expected);
        assert!(output.memories.iter().all(|hit| hit.store.is_some()));
        assert_eq!(output.ranking, SearchRanking::Rank);
    }

    #[test]
    fn a_turn_said_on_no_known_day_has_no_time_a_query_reads() {
        let turn = remote_turn(1, 0);
        let time_of = |query: Option<&str>, time_basis| {
            RemoteSearch {
                query: query.map(str::to_owned),
                time_basis,
                ..remote_request(1, SearchOrder::Recency)
            }
            .time_of(turn.turn.as_ref(), Some(turn.created_at), turn.created_at)
        };
        let observed = super::super::SearchTimeBasis::Observed;
        let created = super::super::SearchTimeBasis::Created;
        assert_eq!(time_of(Some("needle"), observed), None);
        for (query, time_basis) in [(None, observed), (Some("needle"), created), (None, created)] {
            assert_eq!(time_of(query, time_basis), Some(turn.created_at));
        }
    }

    #[test]
    fn recency_orders_all_store_candidates_before_the_global_limit() {
        for time_basis in [
            super::super::SearchTimeBasis::Created,
            super::super::SearchTimeBasis::Observed,
        ] {
            assert_recency_across_stores(time_basis);
        }
    }

    fn assert_recency_across_stores(time_basis: super::super::SearchTimeBasis) {
        let mut local = vec![local_hit(), local_hit()];
        let earlier = |seconds| Some(local_hit().created_at + time::Duration::seconds(seconds));
        local[0].created_at += time::Duration::seconds(100);
        local[1].created_at += time::Duration::seconds(50);
        let mut wiki = vec![remote_hit(1), remote_hit(1)];
        wiki[0].created_at += time::Duration::seconds(300);
        wiki[1].created_at += time::Duration::seconds(100);
        let mut crm = remote_hit(2);
        crm.created_at += time::Duration::seconds(200);
        // Stored late, about an earlier day. The local hits have no occurrence.
        for hit in &mut local {
            hit.occurred_at = None;
        }
        wiki[0].occurred_at = earlier(70);
        crm.occurred_at = earlier(10);
        wiki[1].occurred_at = earlier(5);
        let expected = match time_basis {
            super::super::SearchTimeBasis::Created => {
                // At one time the newer version comes first, as within a store.
                let mut tied = [local[0].memory, wiki[1].handle];
                tied.sort();
                [wiki[0].handle, crm.handle, tied[1], tied[0]]
            }
            super::super::SearchTimeBasis::Observed => {
                [local[0].memory, wiki[0].handle, local[1].memory, crm.handle]
            }
        };
        let request = RemoteSearch {
            time_basis,
            ..remote_request(4, SearchOrder::Recency)
        };
        let mut page = page_of(
            SearchMemoriesOutput {
                mode: Some(SearchMode::Hybrid),
                degraded_to_lexical: true,
                ranking: SearchRanking::Score,
                memories: Vec::new(),
                conversations: None,
                neighbor_edges: Vec::new(),
                next_cursor: Some("opaque-local-cursor".into()),
                has_more: true,
                unanswered: None,
                inventory_unanswered: None,
                unsearched_spaces: Vec::new(),
                omitted: Vec::new(),
            },
            local,
        );
        let answer = |hits| RemoteSearchResult {
            hits,
            degraded_to_lexical: false,
            neighbor_edges: Vec::new(),
        };
        merge_store_hits(
            &mut page,
            vec![(1, answer(wiki)), (2, answer(vec![crm]))],
            &request,
            0,
        );
        let output = page
            .said_once(SearchMemoriesSupersession::HeadsOnly)
            .finish();
        let handles: Vec<_> = output.memories.iter().map(|hit| hit.memory).collect();
        assert_eq!(handles, expected, "{time_basis:?}");
        assert!(output.memories.iter().all(|hit| hit.score > 0.0));
        assert_eq!(output.ranking, SearchRanking::Rank);
        assert_eq!(output.next_cursor.as_deref(), Some("opaque-local-cursor"));
        assert!(output.has_more);
        assert!(output.degraded_to_lexical);
    }

    #[test]
    fn federated_recency_drops_edges_when_remote_hits_displace_every_local_endpoint() {
        let local = local_hit();
        let mut remote = remote_hit(1);
        remote.occurred_at = Some(local.created_at + time::Duration::seconds(1));
        let remote_id = remote.handle;
        let edge = local_reference(local.memory, crate::new_memory_uuid(0));
        let mut page = page_of(
            SearchMemoriesOutput {
                mode: Some(SearchMode::Lexical),
                degraded_to_lexical: false,
                ranking: SearchRanking::Score,
                conversations: None,
                neighbor_edges: Vec::new(),
                memories: Vec::new(),
                next_cursor: Some("local-cursor".into()),
                has_more: true,
                unanswered: None,
                inventory_unanswered: None,
                unsearched_spaces: Vec::new(),
                omitted: Vec::new(),
            },
            vec![local],
        );
        page.edges.local.push(edge);
        merge_store_hits(
            &mut page,
            vec![(
                1,
                RemoteSearchResult {
                    hits: vec![remote],
                    degraded_to_lexical: false,
                    neighbor_edges: Vec::new(),
                },
            )],
            &remote_request(1, SearchOrder::Recency),
            0,
        );
        let mut page = page.said_once(SearchMemoriesSupersession::HeadsOnly);
        page.project_edges(&scoped_ctx(true));
        let output = page.finish();
        assert_eq!(output.memories[0].memory, remote_id);
        assert!(output.neighbor_edges.is_empty());
        assert_eq!(output.next_cursor.as_deref(), Some("local-cursor"));
        assert!(output.has_more);
    }

    #[test]
    fn neighbor_edge_filter_matches_ledger_vectors() {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../../../tests/ledger_vectors.json")).unwrap();
        let rows = vectors["Proxiima.Search.neighborEdgeEligible"]
            .as_array()
            .unwrap();
        let ctx = scoped_ctx(true);
        let args = super::args(SearchMemoriesMode::Lexical);
        for row in rows {
            let source = local_hit();
            let target = local_hit();
            let edge = local_reference(source.memory, target.memory);
            let mut page = page_of(super::super::remote_only_output(&args, true), Vec::new());
            page.edges.local.push(edge);
            if row["in"][2].as_bool().unwrap() {
                page.edges.local.push(edge);
            }
            if row["in"][0].as_bool().unwrap() {
                page.memories.push(Listed::new(source));
            }
            if row["in"][1].as_bool().unwrap() {
                page.memories.push(Listed::new(target));
            }
            let prior_present = row["in"][2].as_bool().unwrap() && !page.memories.is_empty();
            let mut page = page.said_once(SearchMemoriesSupersession::HeadsOnly);
            page.project_edges(&ctx);
            let expected = usize::from(prior_present) + usize::from(row["out"].as_bool().unwrap());
            assert_eq!(page.output.neighbor_edges.len(), expected, "{row}");
        }
    }

    struct CapturingStore {
        listings: std::sync::atomic::AtomicUsize,
        requests: std::sync::Mutex<Vec<RemoteSearch>>,
        reply: Result<RemoteSearchResult, OtherStoresError>,
    }

    impl CapturingStore {
        fn new(reply: Result<RemoteSearchResult, OtherStoresError>) -> Self {
            Self {
                listings: std::sync::atomic::AtomicUsize::new(0),
                requests: std::sync::Mutex::new(Vec::new()),
                reply,
            }
        }
    }

    impl OtherStores for CapturingStore {
        fn stores<'a>(
            &'a self,
            _caller: StoreCaller<'a>,
        ) -> BoxFuture<'a, Result<Vec<StoreInfo>, OtherStoresError>> {
            self.listings
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async {
                Ok(vec![StoreInfo {
                    number: 1,
                    name: "wiki".into(),
                    description: String::new(),
                    schema_ids: vec!["remote/note".into()],
                }])
            })
        }
        fn search<'a>(
            &'a self,
            _caller: StoreCaller<'a>,
            _store: u16,
            args: &'a RemoteSearch,
        ) -> BoxFuture<'a, Result<RemoteSearchResult, OtherStoresError>> {
            self.requests.lock().unwrap().push(args.clone());
            Box::pin(async {
                self.reply.clone().map(|mut reply| {
                    reply
                        .hits
                        .retain(|hit| !args.exclude_schema_ids.contains(&hit.schema_id));
                    let mut found = Vec::new();
                    for hit in &reply.hits {
                        found.push(hit.handle);
                        found.extend(hit.copies.iter().map(|copy| copy.memory));
                    }
                    reply
                        .neighbor_edges
                        .retain(|edge| found.iter().any(|memory| edge.touches(*memory)));
                    reply
                })
            })
        }
        fn read<'a>(
            &'a self,
            _caller: StoreCaller<'a>,
            handle: uuid::Uuid,
            _at: crate::storage_ports::other_stores::ReadAt,
        ) -> BoxFuture<'a, Result<RemoteRead, OtherStoresError>> {
            Box::pin(async move {
                use crate::storage_ports::other_stores::RemoteMemory;
                let reply = self.reply.as_ref().map_err(Clone::clone)?;
                let Some(hit) = reply.hits.iter().find(|hit| {
                    hit.handle == handle || hit.copies.iter().any(|copy| copy.memory == handle)
                }) else {
                    return Ok(RemoteRead::NotFound);
                };
                let mut memory = RemoteMemory::fixture(handle);
                if let Some(body) = &hit.body {
                    memory.body.clone_from(&body.text);
                }
                if let Some(turn) = &hit.turn {
                    let conversation = hit
                        .copies
                        .iter()
                        .find(|copy| copy.memory == handle)
                        .map_or(&turn.conversation_id, |copy| &copy.conversation_id);
                    memory.schema_id.clone_from(&hit.schema_id);
                    memory.occurred_at = hit.occurred_at;
                    memory.payload = serde_json::json!({
                        "speaker":turn.speaker,"text":memory.body,"conversation_id":conversation
                    });
                }
                Ok(RemoteRead::Found(Box::new(memory)))
            })
        }
    }

    fn remote_ctx(port: &Arc<CapturingStore>) -> crate::ToolCtx {
        let mut ctx = super::super::super::memory_spaces::test_ctx::ctx_for(
            crate::UserId::new(uuid::Uuid::now_v7()),
            Vec::new(),
        );
        ctx.try_insert_service(OtherStoresService::new(port.clone()))
            .expect("the fixture context holds no service");
        ctx
    }

    fn remote_args(mode: SearchMemoriesMode) -> super::super::SearchMemoriesArgs {
        let mut request = super::args(mode);
        request.stores = Some(vec![1]);
        request
    }

    pub(super) fn page_from(window: super::super::pagination::Window) -> Page {
        let request = super::args(SearchMemoriesMode::Lexical);
        let mut page = page_of(super::super::remote_only_output(&request, true), Vec::new());
        page.memories = window.hits;
        page.local = Some(super::super::answer::LocalPage {
            positions: window.positions,
            more: window.more,
            merges_copies: false,
            fingerprint: "binding".into(),
            plan: None,
        });
        page
    }

    pub(super) fn assert_bounded(output: &SearchMemoriesOutput) {
        let wire = serde_json::to_value(output).unwrap();
        assert!(serde_json::to_vec(&wire).unwrap().len() <= 32 * 1024);
        assert_eq!(output.has_more, output.next_cursor.is_some());
    }

    pub(super) fn scoped_ctx(read: bool) -> crate::ToolCtx {
        use crate::ToolScope;
        if read {
            context_with(ToolScope::All)
        } else {
            context_with(ToolScope::Palette(
                [crate::ScopeKey::parse("core_search_memories").unwrap()].into(),
            ))
        }
    }

    fn context_with(scope: crate::ToolScope) -> crate::ToolCtx {
        use crate::catalog::core_tools::memory_spaces::test_ctx::make_ctx;
        use crate::{AuthPath, AuthzContext, OwnerId, UserId};
        let subject = UserId::new(uuid::Uuid::from_u128(1));
        let authz = AuthzContext::for_subject(subject, AuthPath::HostBearer);
        make_ctx(OwnerId::from(subject), authz.with_tool_scope(scope))
    }

    #[tokio::test]
    async fn a_single_remote_store_names_the_first_held_back_hit_and_honors_read_scope() {
        let hits: Vec<_> = (0..3)
            .map(|_| RemoteHit {
                body: Some(RemoteBody {
                    text: "🪸".repeat(7800),
                    truncated: false,
                }),
                ..remote_hit(1)
            })
            .collect();
        let ids: Vec<_> = hits.iter().map(|hit| hit.handle).collect();
        let port = Arc::new(CapturingStore::new(Ok(RemoteSearchResult {
            hits,
            degraded_to_lexical: false,
            neighbor_edges: Vec::new(),
        })));
        for read in [true, false] {
            let mut ctx = scoped_ctx(read);
            ctx.try_insert_service(OtherStoresService::new(port.clone()))
                .unwrap();
            let mut args = remote_args(SearchMemoriesMode::Lexical);
            args.schema_id = Some("remote/note".into());
            args.include_body = true;
            let answer = SearchMemoriesTool::call(ctx.clone(), args.clone())
                .await
                .unwrap();
            assert_bounded(&answer);
            assert!(!answer.has_more, "remote hits have no local continuation");
            assert_eq!(answer.memories.len(), 1);
            let advice = answer.omitted.join(" ");
            assert!(advice.contains("2 hits omitted") && advice.contains("stores=[1]"));
            assert!(advice.contains("a small body_max_chars"));
            let uri = |id| format!("proxiima://memory/{id}");
            if read {
                assert_eq!(answer.memories[0].uri, Some(uri(ids[0])));
                assert!(advice.contains("proxiima://memories?ids="));
                assert!(ids[1..].iter().all(|id| advice.contains(&id.to_string())));
                let read = crate::catalog::core_tools::get_memory::remote_memory_output(
                    &ctx,
                    ids[1],
                    crate::catalog::core_tools::get_memory::VersionSelector::Exact,
                    crate::NeighborEdges::None,
                )
                .await
                .unwrap();
                assert_eq!(read.uri, Some(uri(ids[1])));
                assert_eq!(read.body, Some("🪸".repeat(7800)));
            } else {
                assert!(
                    !serde_json::to_string(&answer)
                        .unwrap()
                        .contains("proxiima://memory/")
                );
            }
            // The advised cap shows them all, and so does a search without bodies.
            args.body_max_chars = Some(300);
            let capped = SearchMemoriesTool::call(ctx.clone(), args.clone()).await;
            args.include_body = false;
            let bare = SearchMemoriesTool::call(ctx, args).await;
            for (shorter, body) in [
                (capped.unwrap(), Some("🪸".repeat(300))),
                (bare.unwrap(), None),
            ] {
                assert_bounded(&shorter);
                let shown: Vec<_> = shorter.memories.iter().map(|hit| hit.memory).collect();
                assert_eq!(shown, ids);
                assert!(shorter.memories.iter().all(|hit| hit.body == body));
            }
        }
    }

    #[tokio::test]
    async fn tied_remote_facts_are_recoverable_by_exact_version_or_at_the_issuing_store() {
        for limit in [100, 200, 1000] {
            let hits: Vec<_> = (0..limit)
                .map(|_| RemoteHit {
                    snippet: "a".repeat(512),
                    ..remote_hit(1)
                })
                .collect();
            let ids: std::collections::BTreeSet<_> =
                hits.iter().map(|hit| hit.handle.to_string()).collect();
            let port = Arc::new(CapturingStore::new(Ok(RemoteSearchResult {
                hits,
                degraded_to_lexical: false,
                neighbor_edges: Vec::new(),
            })));
            let mut ctx = scoped_ctx(true);
            let authz = crate::test_fixtures::authenticated_context(ctx.authz().clone());
            ctx = ctx.with_authz(authz);
            ctx.try_insert_service(OtherStoresService::new(port.clone()))
                .unwrap();
            let mut args = remote_args(SearchMemoriesMode::Lexical);
            args.query = None;
            args.mode = None;
            args.order = None;
            args.limit = limit;
            let answer = SearchMemoriesTool::call(ctx.clone(), args).await.unwrap();
            assert_bounded(&answer);
            assert!(!answer.has_more);
            assert!(!answer.memories.is_empty() && answer.memories.len() < ids.len());
            let advice = answer.omitted.join(" ");
            assert!(advice.contains("proxiima://memories?ids="));
            if limit == 1000 {
                assert!(advice.contains("directly at store 1"));
                assert!(advice.contains("stores=[1]") && advice.contains("cursor"));
                continue;
            }
            let mut seen = std::collections::BTreeSet::new();
            for hit in &answer.memories {
                assert!(seen.insert(hit.memory.to_string()));
            }
            for row in read_recovery(&ctx, &advice).await {
                assert!(seen.insert(row.memory));
            }
            assert_eq!(seen, ids);
        }
    }

    fn citing_fact(length: usize) -> RemoteHit {
        RemoteHit {
            snippet: "x".repeat(31000),
            citation: Some(crate::verbs::query::FactCitationReadback {
                cited_object_id: uuid::Uuid::now_v7(),
                cited_object_schema_id: crate::SchemaId::new(format!(
                    "remote/{}",
                    "a".repeat(length)
                )),
            }),
            ..remote_hit(1)
        }
    }

    fn assert_exact_read_request(advice: &str) {
        assert!(
            advice.contains("single-memory") && advice.contains("batch read access"),
            "{advice}"
        );
        assert_eq!(advice.matches("batch read access").count(), 1);
        assert!(advice.contains("memory UUID") && advice.contains("exact version"));
        assert!(!advice.contains("uri"));
    }

    #[tokio::test]
    async fn omitted_metadata_keeps_the_requested_body_and_its_original_truncation() {
        let mut display = remote_hit(1);
        display.title = Some("海".repeat(12_000));
        let mut tagged = remote_hit(1);
        tagged.tags = vec!["海".repeat(12_000)];
        let mut tool = remote_turn(1, 0);
        tool.turn.as_mut().unwrap().tool = Some("x".repeat(33_000));
        let text = format!("{} distinct tail", "🍏\u{1}\"".repeat(700));
        for (mut hit, omission, truncated) in [
            (display, "title", false),
            (tagged, "tags", false),
            (tool, "turn.tool", true),
            (citing_fact(33_000), "citation", false),
            (remote_message_with_copies(2), "counting copies", false),
        ] {
            let preview = hit.turn.is_some();
            let mut args = remote_args(SearchMemoriesMode::Lexical);
            args.include_body = true;
            args.schema_id = (!preview).then(|| hit.schema_id.clone());
            hit.body = Some(RemoteBody {
                text: text.clone(),
                truncated,
            });
            let port = Arc::new(CapturingStore::new(Ok(RemoteSearchResult {
                hits: vec![hit],
                degraded_to_lexical: false,
                neighbor_edges: Vec::new(),
            })));
            let mut ctx = scoped_ctx(false);
            ctx.try_insert_service(OtherStoresService::new(port))
                .unwrap();
            let answer = SearchMemoriesTool::call(ctx, args).await.unwrap();
            assert_bounded(&answer);
            let shown = if preview {
                &answer.conversations.as_ref().unwrap().turns[0]
            } else {
                &answer.memories[0]
            };
            assert_eq!(shown.body.as_ref().unwrap().len(), text.len(), "{omission}");
            assert_eq!(shown.body.as_ref(), Some(&text));
            assert_eq!(shown.body_truncated, truncated.then_some(true));
            assert!(
                !serde_json::to_string(&answer)
                    .unwrap()
                    .contains("proxiima://")
            );
            let advice = answer.omitted.join(" ");
            assert!(advice.contains(omission), "{advice}");
            assert_eq!(advice.contains("body_truncated"), truncated);
            if matches!(omission, "title" | "tags" | "turn.tool") {
                assert_exact_read_request(&advice);
            } else {
                // A citation and a list of copies have their own recovery paths.
                assert!(!advice.contains("batch read access"));
            }
        }
    }

    #[tokio::test]
    async fn shortening_display_text_can_save_the_fact_citation() {
        let hit = citing_fact(3000);
        let cited = hit.citation.clone().unwrap();
        let port = Arc::new(CapturingStore::new(Ok(RemoteSearchResult {
            hits: vec![hit],
            degraded_to_lexical: false,
            neighbor_edges: Vec::new(),
        })));
        let args = remote_args(SearchMemoriesMode::Lexical);
        let answer = SearchMemoriesTool::call(remote_ctx(&port), args)
            .await
            .unwrap();
        assert_bounded(&answer);
        let shown = &answer.memories[0];
        let citation = shown.citation.as_ref().unwrap();
        assert_eq!(citation.cited_object_id, cited.cited_object_id.to_string());
        assert_eq!(
            citation.cited_object_schema_id,
            cited.cited_object_schema_id.as_str()
        );
        let advice = answer.omitted.join(" ");
        assert!(advice.contains("snippet") && !advice.contains("citation"));
    }

    #[tokio::test]
    async fn oversized_citations_name_the_issuing_store_and_only_the_authorized_action() {
        for allowed in [true, false] {
            let leaf = if allowed {
                "core_fact:citation_of_fact"
            } else {
                "core_fact:facts_citing_object"
            };
            let keys = ["core_search_memories", "resource:memory", leaf]
                .map(|key| crate::ScopeKey::parse(key).unwrap());
            let ctx = context_with(crate::ToolScope::Palette(keys.into()));
            let args = super::args(SearchMemoriesMode::Lexical);
            for remote in [true, false] {
                let mut page = page_of(super::super::remote_only_output(&args, true), Vec::new());
                let mut hit =
                    super::super::remote_hit_output(page.asker, 1, citing_fact(33000), false, 1);
                if !remote {
                    hit = FoundMemory {
                        citation: hit.citation,
                        ..local_hit()
                    };
                }
                let store = hit.store.unwrap_or_else(|| ctx.engine().store_number());
                let id = hit.memory;
                page.memories.push(Listed::new(hit));
                // Only the citation is too large. Once omitted, there is
                // space again to recover the displaced remote version.
                let extra = super::super::remote_hit_output(page.asker, 1, remote_hit(1), false, 1);
                let displaced = extra.memory;
                page.memories.push(Listed::new(extra));
                let answer = page.answer(&ctx, &args).await.unwrap();
                assert_bounded(&answer);
                assert!(answer.memories[0].citation.is_none());
                let advice = answer.omitted.join(" ");
                assert!(advice.contains("citation") && advice.contains(&format!("store {store}")));
                assert!(advice.contains(&id.to_string()));
                assert!(advice.contains(&format!("proxiima://memory/{displaced}")));
                assert_eq!(advice.contains("core_fact"), allowed);
                assert_eq!(advice.contains("citation_of_fact"), allowed);
                if allowed {
                    assert!(advice.contains(&format!("fact={id}")));
                }
            }
        }
    }

    pub(super) fn local_turn(id: u128, text: &str) -> super::super::RankedMemoryOutput {
        let mut row = super::ranked_row(1, id, 0.6);
        let said = time::OffsetDateTime::UNIX_EPOCH - time::Duration::days(1);
        row.recency_at = said;
        row.output.occurred_at = Some(said);
        row.output.schema_id = "core/utterance-v1".into();
        row.output.turn = Some(Turn {
            speaker: crate::Speaker::User,
            conversation_id: format!("codex/{id}"),
            tool: Some("codex".into()),
            said_at: Some(said),
        });
        row.output.snippet = text.into();
        row.turn_text = Some(text.into());
        row
    }

    async fn federated_turns(
        rows: Vec<super::super::RankedMemoryOutput>,
        remote: Vec<RemoteHit>,
        order: SearchOrder,
        limit: u32,
    ) -> SearchMemoriesOutput {
        let ctx = scoped_ctx(true);
        let mut args = super::args(SearchMemoriesMode::Lexical);
        args.order = Some(order);
        args.limit = limit;
        args.schema_id = Some("core/utterance-v1".into());
        args.time_basis = super::super::SearchTimeBasis::Observed;
        args.include_body = rows.iter().any(|row| row.output.body.is_some());
        let mut page = page_from(super::super::pagination::keyset(
            rows,
            order,
            args.time_basis,
            limit as usize,
            false,
            None,
            None,
        ));
        page.local.as_mut().unwrap().merges_copies = true;
        let service =
            OtherStoresService::new(Arc::new(CapturingStore::new(Ok(RemoteSearchResult {
                hits: remote,
                degraded_to_lexical: false,
                neighbor_edges: Vec::new(),
            }))));
        let mut request = remote_request(limit, order);
        request.schema_id.clone_from(&args.schema_id);
        request.include_body = args.include_body;
        page.ask_stores(&ctx, &service, &[1], &request, None).await;
        let answer = page.answer(&ctx, &args).await.unwrap();
        assert_bounded(&answer);
        answer
    }

    #[tokio::test]
    async fn federated_forks_show_the_first_admission_at_the_best_message_rank() {
        let remote = remote_turn(1, 0);
        let id = remote.handle;
        let answer = federated_turns(
            vec![
                local_turn(3, "needle A"),
                local_turn(2, "needle B"),
                local_turn(1, "needle A"),
            ],
            vec![remote],
            SearchOrder::Relevance,
            4,
        )
        .await;
        let [first, other, second] = answer.memories.as_slice() else {
            panic!("three distinct messages")
        };
        assert_eq!(first.memory.as_u128(), 1);
        assert_eq!(first.turn.as_ref().unwrap().conversation_id, "codex/1");
        assert_eq!(first.copies.len(), 1);
        assert_eq!(first.copies[0].memory.as_u128(), 3);
        assert_eq!(other.memory, id);
        assert_eq!(second.memory.as_u128(), 2);
        assert_eq!(first.score.to_bits(), other.score.to_bits());
        assert!(first.score > second.score);
        assert!(!answer.has_more);
    }

    #[tokio::test]
    async fn federated_forks_spend_one_place_and_resume_after_the_raw_prefix() {
        for adjacent in [true, false] {
            let (middle, last) = if adjacent {
                // Both copy the first row, but two remarks in codex/3
                // stay distinct (Causa.one_conversation_never_shares_a_message).
                let mut repeated = local_turn(2, "needle A");
                repeated.output.turn.as_mut().unwrap().conversation_id = "codex/3".into();
                (local_turn(3, "needle A"), repeated)
            } else {
                (local_turn(3, "needle B"), local_turn(2, "needle A"))
            };
            let remote = [remote_turn(1, 0), remote_turn(1, 0), remote_turn(1, 1)];
            let [one, two, missed] = remote.each_ref().map(|hit| hit.handle);
            let copy = remote[2].copies[0].memory;
            let answer = federated_turns(
                vec![
                    local_turn(4, "needle A"),
                    middle,
                    last,
                    local_turn(1, "needle C"),
                ],
                remote.into(),
                SearchOrder::Relevance,
                4,
            )
            .await;
            let [first, far, second, next] = answer.memories.as_slice() else {
                panic!("four distinct messages")
            };
            assert_eq!(first.memory.as_u128(), if adjacent { 3 } else { 2 });
            assert_eq!(first.copies[0].memory.as_u128(), 4);
            assert_eq!(far.memory, one);
            assert_eq!(second.memory.as_u128(), if adjacent { 2 } else { 3 });
            assert_eq!(next.memory, two);
            assert_eq!(first.score.to_bits(), far.score.to_bits());
            assert_eq!(second.score.to_bits(), next.score.to_bits());
            let advice = answer.omitted.join(" ");
            for id in [missed, copy] {
                assert!(advice.contains(&id.to_string()));
            }
            let cursor =
                super::decode_cursor(answer.next_cursor.as_deref().unwrap(), "binding").unwrap();
            assert!(
                matches!(cursor.keyset(), Some(super::SearchCursor::Relevance {memory_id,score_bits,seen:3,..})
                if memory_id.into_inner().as_u128()==2 && score_bits==0.6_f32.to_bits())
            );
        }
    }

    #[tokio::test]
    async fn federated_forks_after_a_displaced_message_remain_beyond_the_count_cut() {
        let answer = federated_turns(
            vec![
                local_turn(4, "needle A"),
                local_turn(3, "needle B"),
                local_turn(2, "needle C"),
                local_turn(1, "needle A"),
            ],
            vec![remote_turn(1, 0), remote_turn(1, 0)],
            SearchOrder::Relevance,
            4,
        )
        .await;
        assert_eq!(answer.memories[0].memory.as_u128(), 4);
        assert!(answer.memories[0].copies.is_empty());
        assert_eq!(answer.memories[2].memory.as_u128(), 3);
        let cursor =
            super::decode_cursor(answer.next_cursor.as_deref().unwrap(), "binding").unwrap();
        assert!(
            matches!(cursor.keyset(), Some(super::SearchCursor::Relevance {memory_id,seen:2,..})
            if memory_id.into_inner().as_u128()==3)
        );
    }

    #[tokio::test]
    async fn federated_forks_do_not_cross_an_intervening_row_at_the_byte_cut() {
        let mut intervening = local_turn(3, "needle B");
        intervening.output.body = Some("🧭".repeat(8000));
        intervening.output.body_truncated = false;
        let remote = [remote_turn(1, 0), remote_turn(1, 1)];
        let [kept, missed] = remote.each_ref().map(|hit| hit.handle);
        let copy = remote[1].copies[0].memory;
        let answer = federated_turns(
            vec![
                local_turn(4, "needle A"),
                intervening,
                local_turn(2, "needle A"),
                local_turn(1, "needle C"),
            ],
            remote.into(),
            SearchOrder::Relevance,
            4,
        )
        .await;
        let [first, far] = answer.memories.as_slice() else {
            panic!("only the first two hits fit")
        };
        assert_eq!(first.memory.as_u128(), 4);
        assert!(first.copies.is_empty());
        assert_eq!(far.memory, kept);
        let advice = answer.omitted.join(" ");
        for id in [missed, copy] {
            assert!(advice.contains(&id.to_string()));
        }
        let cursor =
            super::decode_cursor(answer.next_cursor.as_deref().unwrap(), "binding").unwrap();
        assert!(
            matches!(cursor.keyset(), Some(super::SearchCursor::Relevance {memory_id,seen:1,..})
            if memory_id.into_inner().as_u128()==4)
        );
    }

    #[tokio::test]
    async fn federated_forks_keep_their_best_recency_place_before_the_combined_limit() {
        let remote = remote_turn(1, 0);
        let id = remote.handle;
        let answer = federated_turns(
            vec![
                local_turn(4, "needle A"),
                local_turn(3, "needle B"),
                local_turn(2, "needle A"),
                local_turn(1, "needle C"),
            ],
            vec![remote],
            SearchOrder::Recency,
            4,
        )
        .await;
        let [first, second, third, far] = answer.memories.as_slice() else {
            panic!("four distinct messages")
        };
        assert_eq!(first.memory.as_u128(), 2);
        assert_eq!(first.copies[0].memory.as_u128(), 4);
        assert_eq!(second.memory.as_u128(), 3);
        assert_eq!(third.memory.as_u128(), 1);
        assert_eq!(far.memory, id);
        assert_eq!(first.score.to_bits(), far.score.to_bits());
        assert!(!answer.has_more);
    }

    #[tokio::test]
    async fn a_remote_first_page_displaces_no_local_hit_even_when_it_takes_every_place() {
        let ctx = scoped_ctx(true);
        let local = ctx.engine().store_number();
        let mut args = super::args(SearchMemoriesMode::Lexical);
        args.order = Some(SearchOrder::Recency);
        for keep_local in [true, false] {
            let initial = super::super::pagination::keyset(
                vec![super::ranked_row(1, 11, 0.6), super::ranked_row(1, 10, 0.5)],
                SearchOrder::Recency,
                args.time_basis,
                2,
                false,
                None,
                None,
            );
            let mut page = page_from(initial);
            let mut remote = remote_hit(1);
            remote.created_at = time::OffsetDateTime::UNIX_EPOCH + time::Duration::days(1);
            remote.occurred_at = Some(remote.created_at);
            let id = remote.handle;
            let limit = if keep_local { 2 } else { 1 };
            merge_store_hits(
                &mut page,
                vec![(
                    1,
                    RemoteSearchResult {
                        hits: vec![remote],
                        degraded_to_lexical: false,
                        neighbor_edges: Vec::new(),
                    },
                )],
                &remote_request(limit, SearchOrder::Recency),
                local,
            );
            let output = page.answer(&ctx, &args).await.unwrap();
            assert_bounded(&output);
            assert_eq!(output.memories[0].memory, id);
            let next =
                super::decode_cursor(output.next_cursor.as_ref().unwrap(), "binding").unwrap();
            if keep_local {
                assert!(
                    matches!(next.keyset(), Some(super::SearchCursor::Recency {memory_id, seen:1, ..}) if memory_id.into_inner().as_u128()==11)
                );
            } else {
                assert_eq!(
                    next,
                    super::PageCursor::Plain(super::ResumePoint::LocalStart)
                );
                let statements = super::statements(vec![super::lane(1, None)]);
                let positions =
                    super::cursor_positions(Some(&next), super::MergeKind::Keyset, &statements)
                        .unwrap();
                assert_eq!(positions, [super::super::ListPosition::default()]);
            }
        }
    }

    #[tokio::test]
    async fn a_byte_cut_resumes_each_rank_at_its_original_score_bits_before_store_fusion() {
        let ctx = scoped_ctx(true);
        let args = super::args(SearchMemoriesMode::Lexical);
        let score = f32::from_bits(0.7_f32.to_bits() + 1);
        let lists = [1, 2].map(|owner| {
            let mut row = super::ranked_row(owner, owner * 10, score);
            row.output.snippet = "\u{1}€".repeat(2200);
            super::super::RankedList {
                owner: super::lane(owner, None).space.owner,
                position: super::super::ListPosition::default(),
                rows: vec![row],
            }
        });
        let mut page = page_from(super::super::pagination::ranked(
            lists.into(),
            args.time_basis,
            50,
            false,
        ));
        let mut far = remote_hit(1);
        far.snippet = "猫".repeat(7000);
        let far_id = far.handle;
        merge_store_hits(
            &mut page,
            vec![(
                1,
                RemoteSearchResult {
                    hits: vec![far],
                    degraded_to_lexical: false,
                    neighbor_edges: Vec::new(),
                },
            )],
            &remote_request(50, SearchOrder::Relevance),
            ctx.engine().store_number(),
        );
        let answer = page.answer(&ctx, &args).await.unwrap();
        assert_bounded(&answer);
        assert_eq!(answer.memories.len(), 1);
        assert_eq!(answer.memories[0].memory.as_u128(), 20);
        assert!(
            answer
                .omitted
                .join(" ")
                .contains(&format!("proxiima://memory/{far_id}"))
        );
        let cursor = super::decode_cursor(answer.next_cursor.as_ref().unwrap(), "binding").unwrap();
        let super::PageCursor::Plain(super::ResumePoint::Ranked(ranked)) = cursor else {
            panic!("one ranked position")
        };
        assert_eq!(ranked.lists.len(), 1);
        assert_eq!(ranked.lists[0].consumed, 1);
        assert!(
            matches!(ranked.lists[0].after, super::SearchCursor::Relevance{ score_bits, memory_id, .. } if score_bits==score.to_bits() && memory_id.into_inner().as_u128()==20)
        );
    }

    #[tokio::test]
    async fn oversized_first_hit_without_a_body_beats_the_older_scan_frontier() {
        let ctx = scoped_ctx(true);
        let mut args = super::args(SearchMemoriesMode::Lexical);
        args.order = Some(SearchOrder::Recency);
        let first = super::ranked_row(1, 14, 0.75);
        let second = super::ranked_row(1, 13, 0.5);
        let frontier = (
            first.recency_at,
            super::MemoryId::new(uuid::Uuid::from_u128(6)),
        );
        let mut page = page_from(super::super::pagination::keyset(
            vec![first, second],
            SearchOrder::Recency,
            args.time_basis,
            50,
            false,
            Some(frontier),
            None,
        ));
        let hit = page.memories[0].shown_mut();
        let text = "🍎\u{1}ß\"".repeat(4000);
        hit.title = Some(text.clone());
        hit.tags = vec![text.clone()];
        hit.snippet = format!("🧭{text}");
        let answer = page.answer(&ctx, &args).await.unwrap();
        assert_bounded(&answer);
        assert_eq!(answer.memories.len(), 1);
        let hit = &answer.memories[0];
        let snippet = hit.snippet.as_deref().expect("nothing else says it");
        let snippet = snippet.strip_prefix('🧭').expect("its first words");
        assert!(!snippet.is_empty() && text.starts_with(snippet));
        assert!(text.starts_with(hit.title.as_ref().unwrap()));
        assert!(hit.body.is_none() && hit.body_truncated.is_none());
        let advice = answer.omitted.join(" ");
        for field in [
            "title",
            "tags",
            "snippet",
            "include_body",
            "next_cursor",
            "uri",
        ] {
            assert!(advice.contains(field), "{field}");
        }
        let cursor = super::decode_cursor(answer.next_cursor.as_ref().unwrap(), "binding").unwrap();
        assert!(
            matches!(cursor.keyset(), Some(super::SearchCursor::Recency{memory_id,seen:1,..}) if memory_id.into_inner()==hit.memory)
        );
    }

    #[tokio::test]
    async fn edge_samples_and_turn_previews_share_the_answer_limit() {
        let batch = ["core_search_memories", "resource:memories"]
            .map(|key| crate::ScopeKey::parse(key).unwrap());
        for (ctx, single) in [
            (scoped_ctx(true), true),
            (context_with(crate::ToolScope::Palette(batch.into())), false),
        ] {
            let mut args = super::args(SearchMemoriesMode::Lexical);
            args.neighbor_edges = crate::NeighborEdges::All;
            let mut page = page_from(super::super::pagination::keyset(
                vec![super::ranked_row(1, 1, 0.5)],
                args.order(),
                args.time_basis,
                50,
                false,
                None,
                None,
            ));
            let source = page.memories[0].shown().memory;
            page.edges.local = (0..400)
                .map(|_| local_reference(source, crate::new_memory_uuid(0)))
                .collect();
            page.turns = Some(OnlyPage {
                hits: vec![Listed::new(local_hit())],
                has_more: false,
            });
            let last = super::super::neighbor_edges_from_rows(
                &ctx,
                vec![*page.edges.local.last().unwrap()],
            );
            let last = serde_json::to_value(&last[0]).unwrap();
            let answer = page.answer(&ctx, &args).await.unwrap();
            assert_bounded(&answer);
            let advice = answer.omitted.join(" ");
            assert!(answer.conversations.as_ref().unwrap().has_more);
            assert!(advice.contains("core/utterance-v1"));
            assert!(answer.neighbor_edges.len() < 400);
            let mut extended = serde_json::to_value(&answer).unwrap();
            extended["neighbor_edges"]
                .as_array_mut()
                .unwrap()
                .push(last);
            assert!(serde_json::to_vec(&extended).unwrap().len() > 32 * 1024);
            assert_eq!(advice.contains("?neighbor_edges=all"), single);
            if !single {
                assert!(
                    answer.memories[0]
                        .uri
                        .as_ref()
                        .unwrap()
                        .starts_with("proxiima://memories?ids=")
                );
                assert!(!advice.contains("?neighbor_edges="));
            }
        }
    }

    #[tokio::test]
    async fn shortening_display_text_keeps_copy_edges_and_scopes_the_recovery() {
        let mut turn = remote_turn(1, 2);
        turn.snippet = "🌱\u{1}".repeat(4000);
        // The displayed turn cannot fit even without its copies. The
        // copy carrying the edges fits once the turn metadata is omitted.
        let primary = turn.turn.as_mut().unwrap();
        primary.said_at = turn.occurred_at;
        primary.conversation_id = format!("codex/{}", "🍏".repeat(10000));
        turn.copies[0].conversation_id = format!("codex/{}", "b".repeat(12000));
        let copy = turn.copies[0].memory;
        let neighbor_edges = (0..400)
            .map(|_| RemoteEdge {
                source: crate::new_memory_uuid(1),
                target: RemoteEdgeTarget::Visible(copy),
                kind: crate::EdgeKind::Reference,
            })
            .collect();
        let port = Arc::new(CapturingStore::new(Ok(RemoteSearchResult {
            hits: vec![turn],
            degraded_to_lexical: false,
            neighbor_edges,
        })));
        for resource in [Some("resource:memory"), Some("resource:memories"), None] {
            let keys = std::iter::once("core_search_memories")
                .chain(resource)
                .map(|key| crate::ScopeKey::parse(key).unwrap())
                .collect();
            let mut ctx = context_with(crate::ToolScope::Palette(keys));
            ctx.try_insert_service(OtherStoresService::new(port.clone()))
                .unwrap();
            let mut args = remote_args(SearchMemoriesMode::Lexical);
            args.limit = 1;
            args.neighbor_edges = crate::NeighborEdges::Structural;
            args.schema_id = Some("core/utterance-v1".into());
            let answer = SearchMemoriesTool::call(ctx, args).await.unwrap();
            assert_bounded(&answer);
            assert!(answer.memories[0].turn.is_none());
            assert_eq!(answer.memories[0].copies.len(), 2);
            assert!(!answer.neighbor_edges.is_empty() && answer.neighbor_edges.len() < 400);
            assert!(
                answer
                    .neighbor_edges
                    .iter()
                    .all(|edge| edge.target == copy.to_string())
            );
            let advice = answer.omitted.join(" ");
            assert!(advice.contains("snippet") && advice.contains("neighbor edges"));
            assert!(advice.contains("conversation_id"));
            let recovery = answer
                .omitted
                .iter()
                .find(|line| line.contains("conversation_id"))
                .unwrap();
            assert!(recovery.contains("exact version"));
            assert_eq!(recovery.contains("uri"), resource.is_some());
            assert_eq!(recovery.contains("batch read access"), resource.is_none());
            assert!(!advice.contains("fewer hits"));
            let wire = serde_json::to_string(&answer).unwrap();
            if resource == Some("resource:memory") {
                assert!(advice.contains("copies"));
                assert!(advice.contains(&format!(
                    "proxiima://memory/{copy}?neighbor_edges=structural"
                )));
            } else {
                assert!(advice.contains("single-memory read access"));
                assert!(!wire.contains("proxiima://memory/") && !wire.contains("?neighbor_edges="));
                assert_eq!(
                    wire.contains("proxiima://memories?ids="),
                    resource.is_some()
                );
            }
        }
    }

    #[tokio::test]
    async fn shortening_a_large_hit_preserves_the_filtered_schema_and_conversation() {
        let schema = format!("remote/{}", "a".repeat(3000));
        let conversation = format!("codex/{}", "ß".repeat(1500));
        let mut note = remote_hit(1);
        note.schema_id.clone_from(&schema);
        let mut turn = remote_turn(1, 0);
        turn.turn
            .as_mut()
            .unwrap()
            .conversation_id
            .clone_from(&conversation);
        for mut hit in [note, turn] {
            hit.snippet = "猫".repeat(12000);
            let mut args = remote_args(SearchMemoriesMode::Lexical);
            args.schema_id = Some(hit.schema_id.clone());
            let port = Arc::new(CapturingStore::new(Ok(RemoteSearchResult {
                hits: vec![hit],
                degraded_to_lexical: false,
                neighbor_edges: Vec::new(),
            })));
            let answer = SearchMemoriesTool::call(remote_ctx(&port), args.clone())
                .await
                .unwrap();
            assert_bounded(&answer);
            let shown = &answer.memories[0];
            assert_eq!(Some(&shown.schema_id), args.schema_id.as_ref());
            if shown.schema_id != schema {
                assert_eq!(shown.turn.as_ref().unwrap().conversation_id, conversation);
            }
        }
    }

    #[tokio::test]
    async fn an_unrepresentable_required_schema_refuses_with_only_an_authorized_read_hint() {
        for read in [true, false] {
            let args = super::args(SearchMemoriesMode::Lexical);
            let mut page = page_of(super::super::remote_only_output(&args, true), Vec::new());
            let mut hit = local_hit();
            hit.schema_id = "x".repeat(33000);
            let uri = format!("proxiima://memory/{}", hit.memory);
            page.memories.push(Listed::new(hit));
            let refusal = page.answer(&scoped_ctx(read), &args).await.unwrap_err();
            let ToolError::InvalidInput(message) = refusal else {
                panic!("required identity")
            };
            assert_eq!(message.contains(&uri), read);
            assert!(message.len() < 512);
        }
    }

    #[tokio::test]
    async fn an_oversized_conversation_id_is_not_presented_as_a_different_id() {
        let args = super::args(SearchMemoriesMode::Lexical);
        let expected = crate::NextTurn {
            speaker: crate::Speaker::Agent,
            line: "💡".repeat(160),
        };
        for read in [true, false] {
            let mut page = page_of(super::super::remote_only_output(&args, true), Vec::new());
            let mut turn = remote_turn(1, 0);
            turn.turn.as_mut().unwrap().conversation_id = "🍏".repeat(10000);
            turn.next_turn = Some(crate::NextTurn {
                speaker: crate::Speaker::Agent,
                line: format!("{}extra", expected.line),
            });
            let hit = super::super::remote_hit_output(page.asker, 1, turn, false, 1);
            page.turns = Some(OnlyPage {
                hits: vec![Listed::new(hit)],
                has_more: false,
            });
            let answer = page.answer(&scoped_ctx(read), &args).await.unwrap();
            assert_bounded(&answer);
            let hit = &answer.conversations.as_ref().unwrap().turns[0];
            assert_eq!(
                hit.uri,
                read.then(|| format!("proxiima://memory/{}", hit.memory))
            );
            assert!(hit.turn.is_none());
            assert_eq!(hit.next_turn.as_ref(), Some(&expected));
            let advice = answer.omitted.join(" ");
            assert!(advice.contains("conversation_id"));
            assert!(advice.contains("exact version"));
            assert_eq!(advice.contains("uri"), read);
            assert_eq!(advice.contains("batch read access"), !read);
            assert!(!advice.contains("next_turn"));
            assert!(!advice.contains("proxiima://conversation"));
            if !read {
                assert!(
                    !serde_json::to_string(&answer)
                        .unwrap()
                        .contains("proxiima://")
                );
            }
        }
    }

    #[tokio::test]
    async fn a_page_that_cannot_even_name_its_unsearched_spaces_refuses_instead_of_hiding_them() {
        let args = super::args(SearchMemoriesMode::Semantic);
        let mut page = page_of(super::super::remote_only_output(&args, true), Vec::new());
        page.output.unsearched_spaces = (0..1000)
            .map(|_| uuid::Uuid::now_v7().to_string())
            .collect();
        let refusal = page.answer(&scoped_ctx(true), &args).await.unwrap_err();
        assert!(
            matches!(refusal,ToolError::InvalidInput(message) if message.contains("Narrow the spaces"))
        );
    }

    #[tokio::test]
    async fn remote_search_receives_every_filter_and_the_requested_mode() {
        let since = time::OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap();
        let until = since + time::Duration::days(1);
        for mode in [SearchMemoriesMode::Hybrid, SearchMemoriesMode::Semantic] {
            let port = Arc::new(CapturingStore::new(Ok(RemoteSearchResult {
                hits: Vec::new(),
                degraded_to_lexical: false,
                neighbor_edges: Vec::new(),
            })));
            let mut request = remote_args(mode);
            request.limit = 100;
            request.kind = Some(MemoryKind::Fact);
            request.schema_id = Some("remote/note".into());
            request.tags = vec![" Rust ".into(), "rust".into(), String::new(), "ZED".into()];
            request.tag_match = TagMatch::All;
            request.since = Some(
                since
                    .format(&time::format_description::well_known::Rfc3339)
                    .unwrap(),
            );
            request.until = Some(
                until
                    .format(&time::format_description::well_known::Rfc3339)
                    .unwrap(),
            );
            request.time_basis = super::super::SearchTimeBasis::Observed;
            request.order = Some(SearchOrder::Recency);
            request.supersession = SearchMemoriesSupersession::All;
            request.min_score = Some(0.4);
            request.semantic_weight = matches!(mode, SearchMemoriesMode::Hybrid).then_some(0.7);
            request.include_body = matches!(mode, SearchMemoriesMode::Hybrid);
            request.neighbor_edges = if request.include_body {
                crate::NeighborEdges::Structural
            } else {
                crate::NeighborEdges::None
            };
            request.body_max_chars = request.include_body.then_some(3);
            let semantic_weight = request.semantic_weight;
            let ctx = remote_ctx(&port);
            let owner = ctx.owner();
            SearchMemoriesTool::call(ctx, request).await.unwrap();
            assert_eq!(
                *port.requests.lock().unwrap(),
                vec![RemoteSearch {
                    query: Some("needle".into()),
                    spaces: vec![ResolvedMemorySpace {
                        key: "current".into(),
                        label: "Your own space".into(),
                        owner,
                    }],
                    limit: 50,
                    kind: Some(EntityKind::Fact),
                    schema_id: Some("remote/note".into()),
                    exclude_schema_ids: Vec::new(),
                    tags: vec!["rust".into(), "zed".into()],
                    tag_match: TagMatch::All,
                    mode: SearchMode::from(mode),
                    time_basis: super::super::SearchTimeBasis::Observed,
                    since: Some(since),
                    until: Some(until),
                    order: SearchOrder::Recency,
                    supersession: SupersessionStatus::IncludeSuperseded,
                    min_score: Some(0.4),
                    semantic_weight,
                    include_body: matches!(mode, SearchMemoriesMode::Hybrid),
                    body_max_chars: if matches!(mode, SearchMemoriesMode::Hybrid) {
                        3
                    } else {
                        crate::MAX_TEXT_CAP_CHARS
                    },
                    neighbor_edges: if matches!(mode, SearchMemoriesMode::Hybrid) {
                        crate::NeighborEdges::Structural
                    } else {
                        crate::NeighborEdges::None
                    },
                }]
            );
        }
    }

    #[tokio::test]
    async fn remote_search_carries_each_asked_space_once() {
        let subject = crate::UserId::new(uuid::Uuid::now_v7());
        let group = crate::OwnerId::from(crate::GroupId::new(uuid::Uuid::now_v7()));
        let group_key = super::super::super::memory_spaces::MemorySpaceKey::owner(group).to_wire();
        let port = Arc::new(CapturingStore::new(Ok(RemoteSearchResult {
            hits: Vec::new(),
            degraded_to_lexical: false,
            neighbor_edges: Vec::new(),
        })));
        let mut ctx = super::super::super::memory_spaces::test_ctx::ctx_for(
            subject,
            vec![(group, crate::access::Role::viewer())],
        );
        ctx.try_insert_service(OtherStoresService::new(port.clone()))
            .expect("the fixture context holds no service");
        let own = ctx.owner();
        let mut request = remote_args(SearchMemoriesMode::Lexical);
        // The caller's own key and bare owner id name one space.
        request.spaces = vec![group_key.clone(), "current".into(), own.to_string()];
        SearchMemoriesTool::call(ctx, request).await.unwrap();
        let requests = port.requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "the memories, and the turns apart");
        for request in requests.iter() {
            let asked: Vec<_> = request
                .spaces
                .iter()
                .map(|space| (space.key.as_str(), space.owner))
                .collect();
            assert_eq!(asked, [(group_key.as_str(), group), ("current", own)]);
        }
    }

    /// A host that resolves a space's Owner to another Owner changes what a
    /// remote store is asked about too: the request carries the resolved
    /// Owner under the key the caller used.
    #[tokio::test]
    async fn remote_search_carries_the_owner_the_read_gate_resolved() {
        let requested = crate::OwnerId::from(crate::UserId::new(uuid::Uuid::from_u128(1)));
        let resolved = crate::OwnerId::from(crate::GroupId::new(uuid::Uuid::from_u128(2)));
        let mut registry = crate::SpiiceRegistry::new();
        registry.set_owner_resolver_or_panic_for_tests(Arc::new(super::MovingResolver {
            from: requested,
            to: resolved,
            calls: std::sync::atomic::AtomicUsize::new(0),
        }));
        let engine = super::search_engine(
            registry,
            crate::StoragePorts::rejecting_for_tests(),
            crate::test_fixtures::TestEmbeddingRouter::default(),
        );
        let authz = crate::AuthzContext::for_subject_with_role(
            requested.as_user(),
            [(resolved, crate::access::Role::admin())],
            crate::AuthPath::HostBearer,
        );
        let mut ctx = crate::test_fixtures::tool_ctx_on(
            requested,
            authz,
            engine,
            crate::SpiiceServices::default(),
            crate::ToolCaller::new("test", "test", "0"),
        );
        let port = Arc::new(CapturingStore::new(Ok(RemoteSearchResult {
            hits: Vec::new(),
            degraded_to_lexical: false,
            neighbor_edges: Vec::new(),
        })));
        ctx.try_insert_service(OtherStoresService::new(port.clone()))
            .expect("the fixture context holds no service");
        let mut request = remote_args(SearchMemoriesMode::Lexical);
        request.spaces = vec!["current".into()];
        SearchMemoriesTool::call(ctx, request).await.unwrap();
        let requests = port.requests.lock().unwrap();
        assert_eq!(
            requests[0].spaces,
            [ResolvedMemorySpace {
                key: "current".into(),
                label: "Your own space".into(),
                owner: resolved,
            }]
        );
    }

    #[tokio::test]
    async fn a_cursor_on_a_remote_only_search_is_refused_before_its_spaces_resolve() {
        let port = Arc::new(CapturingStore::new(Ok(RemoteSearchResult {
            hits: Vec::new(),
            degraded_to_lexical: false,
            neighbor_edges: Vec::new(),
        })));
        let mut request = remote_args(SearchMemoriesMode::Lexical);
        request.cursor = Some("anything".into());
        request.spaces = vec![uuid::Uuid::now_v7().to_string()];
        let refused = SearchMemoriesTool::call(remote_ctx(&port), request).await;
        assert!(
            matches!(&refused, Err(ToolError::InvalidInput(message)) if message.starts_with("cursor:")),
            "{refused:?}"
        );
    }

    #[tokio::test]
    async fn a_skipped_listing_of_other_stores_only_is_refused() {
        let port = Arc::new(CapturingStore::new(Ok(RemoteSearchResult {
            hits: Vec::new(),
            degraded_to_lexical: false,
            neighbor_edges: Vec::new(),
        })));
        let mut request = remote_args(SearchMemoriesMode::Lexical);
        request.query = None;
        request.mode = None;
        request.order = Some(SearchOrder::Recency);
        request.skip = 1;
        let refused = SearchMemoriesTool::call(remote_ctx(&port), request).await;
        assert!(
            matches!(&refused, Err(ToolError::InvalidInput(message)) if message.starts_with("skip:")),
            "{refused:?}"
        );
        assert!(port.requests.lock().unwrap().is_empty());
    }

    /// A skipped window lists this store only, so a selection that names
    /// another store beside it is refused, never narrowed in silence.
    #[tokio::test]
    async fn a_skipped_listing_that_names_another_store_is_refused() {
        let port = Arc::new(CapturingStore::new(Ok(RemoteSearchResult {
            hits: Vec::new(),
            degraded_to_lexical: false,
            neighbor_edges: Vec::new(),
        })));
        let ctx = remote_ctx(&port);
        let local = ctx.engine().store_number();
        let mut request = remote_args(SearchMemoriesMode::Lexical);
        request.query = None;
        request.mode = None;
        request.order = Some(SearchOrder::Recency);
        request.stores = Some(vec![local, 1]);
        request.skip = 1;
        let refused = SearchMemoriesTool::call(ctx, request).await;
        assert!(
            matches!(&refused, Err(ToolError::InvalidInput(message))
                if message.contains(&format!("pass stores: [{local}]"))),
            "{refused:?}"
        );
        assert!(port.requests.lock().unwrap().is_empty());
        assert_eq!(
            port.listings.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a skipped window reads no inventory"
        );
    }

    /// An empty `stores` is refused alike with and without a skip: omitted
    /// selects the default route, empty selects nothing.
    #[tokio::test]
    async fn an_empty_store_selection_is_refused_with_or_without_a_skip() {
        for skip in [0, 1] {
            let port = Arc::new(CapturingStore::new(Ok(RemoteSearchResult {
                hits: Vec::new(),
                degraded_to_lexical: false,
                neighbor_edges: Vec::new(),
            })));
            let mut request = remote_args(SearchMemoriesMode::Lexical);
            request.query = None;
            request.mode = None;
            request.order = Some(SearchOrder::Recency);
            request.stores = Some(Vec::new());
            request.skip = skip;
            let refused = SearchMemoriesTool::call(remote_ctx(&port), request).await;
            assert!(
                matches!(&refused, Err(ToolError::InvalidInput(message))
                    if message == "stores must name at least one store when given"),
                "skip {skip}: {refused:?}"
            );
            assert_eq!(
                port.listings.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "refused before any route reads the store list"
            );
        }
    }

    #[tokio::test]
    async fn remote_search_refuses_a_space_the_caller_cannot_use() {
        let port = Arc::new(CapturingStore::new(Ok(RemoteSearchResult {
            hits: Vec::new(),
            degraded_to_lexical: false,
            neighbor_edges: Vec::new(),
        })));
        let mut request = remote_args(SearchMemoriesMode::Lexical);
        request.spaces = vec![uuid::Uuid::now_v7().to_string()];
        let refused = SearchMemoriesTool::call(remote_ctx(&port), request).await;
        assert!(
            matches!(refused, Err(ToolError::InvalidInput(_))),
            "{refused:?}"
        );
        assert!(port.requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn remote_listing_forwards_absent_query_and_exclusions() {
        let port = Arc::new(CapturingStore::new(Ok(RemoteSearchResult {
            hits: vec![remote_hit(1)],
            degraded_to_lexical: false,
            neighbor_edges: Vec::new(),
        })));
        let mut request = remote_args(SearchMemoriesMode::Lexical);
        request.query = None;
        request.mode = None;
        request.order = Some(SearchOrder::Recency);
        request.exclude_schema_ids = vec!["b".into(), "a".into()];
        let output = SearchMemoriesTool::call(remote_ctx(&port), request)
            .await
            .expect("listing reaches the remote port");
        let captured = &port.requests.lock().unwrap()[0];
        assert_eq!(captured.query, None);
        assert_eq!(captured.exclude_schema_ids, vec!["b", "a"]);
        assert_eq!(captured.mode, SearchMode::Lexical);
        assert_eq!(output.mode, None);
        assert_eq!(output.ranking, SearchRanking::Score);
        assert_eq!(output.memories.len(), 1);
        assert_eq!(output.memories[0].score, 0.0);
        assert_eq!(output.memories[0].lexical_score, 0.0);
        assert_eq!(output.memories[0].similarity_score, 0.0);
    }

    #[tokio::test]
    async fn text_recovery_requires_a_prefix_on_an_otherwise_complete_preview() {
        for (include, cap, upstream) in [
            (false, 1, false),
            (true, 3, false),
            (true, 1, false),
            (true, 3, true),
        ] {
            let mut turn = remote_turn(1, 0);
            turn.body = Some(RemoteBody {
                text: "αβγ".into(),
                truncated: upstream,
            });
            let port = Arc::new(CapturingStore::new(Ok(RemoteSearchResult {
                hits: vec![turn],
                degraded_to_lexical: false,
                neighbor_edges: Vec::new(),
            })));
            let mut ctx = scoped_ctx(false);
            ctx.try_insert_service(OtherStoresService::new(port))
                .unwrap();
            let mut request = remote_args(SearchMemoriesMode::Lexical);
            request.include_body = include;
            request.body_max_chars = Some(cap);
            let answer = SearchMemoriesTool::call(ctx, request).await.unwrap();
            assert_bounded(&answer);
            assert!(answer.memories.is_empty());
            assert!(
                !serde_json::to_string(&answer)
                    .unwrap()
                    .contains("proxiima://")
            );
            let hit = &answer.conversations.as_ref().unwrap().turns[0];
            let cut = include && (upstream || cap < 3);
            assert_eq!(hit.body_truncated, cut.then_some(true));
            let advice = answer.omitted.join(" ");
            assert_eq!(advice.contains("include_body=true"), !include);
            if cut {
                assert!(advice.contains("body_truncated"));
                assert_exact_read_request(&advice);
            } else {
                assert!(!advice.contains("read access"));
            }
        }
    }

    #[tokio::test]
    async fn remote_body_is_capped_and_absent_when_not_requested() {
        let mut hit = remote_hit(1);
        hit.body = Some(RemoteBody {
            text: "αβγδεζ".into(),
            truncated: false,
        });
        let port = Arc::new(CapturingStore::new(Ok(RemoteSearchResult {
            hits: vec![hit],
            degraded_to_lexical: false,
            neighbor_edges: Vec::new(),
        })));
        let mut request = remote_args(SearchMemoriesMode::Lexical);
        request.include_body = true;
        request.body_max_chars = Some(3);
        let output = SearchMemoriesTool::call(remote_ctx(&port), request)
            .await
            .expect("remote body reaches output");
        assert_eq!(output.memories[0].body.as_deref(), Some("αβγ"));
        assert_eq!(output.memories[0].body_truncated, Some(true));

        let mut hit = remote_hit(1);
        hit.body = Some(RemoteBody {
            text: "αβ".into(),
            truncated: true,
        });
        let port = Arc::new(CapturingStore::new(Ok(RemoteSearchResult {
            hits: vec![hit],
            degraded_to_lexical: false,
            neighbor_edges: Vec::new(),
        })));
        let mut request = remote_args(SearchMemoriesMode::Lexical);
        request.include_body = true;
        request.body_max_chars = Some(3);
        let output = SearchMemoriesTool::call(remote_ctx(&port), request)
            .await
            .expect("upstream truncation reaches output");
        assert_eq!(output.memories[0].body.as_deref(), Some("αβ"));
        assert_eq!(output.memories[0].body_truncated, Some(true));

        let mut hit = remote_hit(1);
        hit.body = Some(RemoteBody {
            text: "αβγ".into(),
            truncated: false,
        });
        let port = Arc::new(CapturingStore::new(Ok(RemoteSearchResult {
            hits: vec![hit],
            degraded_to_lexical: false,
            neighbor_edges: Vec::new(),
        })));
        let mut request = remote_args(SearchMemoriesMode::Lexical);
        request.include_body = true;
        request.body_max_chars = Some(3);
        let output = SearchMemoriesTool::call(remote_ctx(&port), request)
            .await
            .expect("a body at the cap is whole");
        assert_eq!(output.memories[0].body.as_deref(), Some("αβγ"));
        assert_eq!(output.memories[0].body_truncated, None);

        let mut request = remote_args(SearchMemoriesMode::Lexical);
        request.include_body = false;
        let output = SearchMemoriesTool::call(remote_ctx(&port), request)
            .await
            .expect("remote body can be omitted");
        assert_eq!(output.memories[0].body, None);
        assert_eq!(output.memories[0].body_truncated, None);
    }

    /// The turns are left out of the question for the memories once, and
    /// never as one name more than a store accepts. Where the caller's own
    /// list is full, the answer leaves them out instead and names the store,
    /// whose memories may have lost their places to them.
    #[tokio::test]
    async fn another_store_is_asked_within_the_exclusion_limit() {
        let turns = || "core/utterance-v1".to_owned();
        let full: Vec<String> = (0..super::super::MAX_EXCLUDED_SCHEMA_IDS)
            .map(|index| format!("remote/kind-{index}"))
            .collect();
        for (named, asked, apart, whole) in [
            (Vec::new(), vec![vec![turns()], Vec::new()], true, true),
            (vec![turns()], vec![vec![turns()]], false, true),
            (full.clone(), vec![full.clone(), full], true, false),
        ] {
            let turn = remote_turn(1, 0);
            let port = Arc::new(CapturingStore::new(Ok(RemoteSearchResult {
                hits: vec![turn.clone()],
                degraded_to_lexical: false,
                neighbor_edges: Vec::new(),
            })));
            let mut request = remote_args(SearchMemoriesMode::Lexical);
            request.exclude_schema_ids = named;
            let output = SearchMemoriesTool::call(remote_ctx(&port), request)
                .await
                .expect("the search is answered");
            let sent = port.requests.lock().unwrap();
            let sent: Vec<_> = sent
                .iter()
                .map(|request| request.exclude_schema_ids.clone())
                .collect();
            assert_eq!(sent, asked);
            assert_eq!(
                output.unanswered.map(|stores| stores.is_empty()),
                Some(whole)
            );
            if apart {
                assert!(output.memories.is_empty());
                let turns = output.conversations.expect("the turns stand apart").turns;
                assert_eq!(turns.len(), 1);
                assert_eq!(turns[0].memory, turn.handle);
            }
        }
    }

    fn remote_message_with_copies(number: usize) -> RemoteHit {
        let mut hit = remote_turn(1, number);
        hit.turn.as_mut().unwrap().said_at = hit.occurred_at;
        hit.snippet = "moonstone".into();
        hit.body = Some(RemoteBody {
            text: hit.snippet.clone(),
            truncated: false,
        });
        hit.copies[0].conversation_id = format!("codex/{}", "a".repeat(33000));
        hit
    }

    async fn read_recovery(
        ctx: &crate::ToolCtx,
        advice: &str,
    ) -> Vec<crate::catalog::core_tools::get_memory::GetMemoryOutput> {
        use crate::catalog::core_tools::{get_memories, get_memory};
        let mut rows = Vec::new();
        for uri in advice.split_whitespace() {
            if let Some(id) = uri.strip_prefix("proxiima://memory/") {
                let args = serde_json::from_value(serde_json::json!({"memory":id})).unwrap();
                rows.push(get_memory::get_memory(ctx.clone(), args).await.unwrap());
            } else if let Some(ids) = uri.strip_prefix("proxiima://memories?ids=") {
                let ids: Vec<_> = ids.split(',').collect();
                let args = serde_json::from_value(serde_json::json!({"memories":ids})).unwrap();
                let batch = get_memories::get_memories(ctx.clone(), args).await.unwrap();
                assert!(batch.missing.is_empty() && batch.unanswered.is_empty());
                rows.extend(batch.memories);
            }
        }
        rows
    }

    #[tokio::test]
    async fn remote_copy_reads_recover_each_version_for_previews_and_named_turns() {
        let hit = remote_message_with_copies(2);
        let port = Arc::new(CapturingStore::new(Ok(RemoteSearchResult {
            hits: vec![hit.clone()],
            degraded_to_lexical: false,
            neighbor_edges: Vec::new(),
        })));
        for (resource, prefix) in [
            ("resource:memory", "proxiima://memory/"),
            ("resource:memories", "proxiima://memories?ids="),
        ] {
            let keys =
                ["core_search_memories", resource].map(|key| crate::ScopeKey::parse(key).unwrap());
            let mut ctx = context_with(crate::ToolScope::Palette(keys.into()));
            let authz = crate::test_fixtures::authenticated_context(ctx.authz().clone());
            ctx = ctx.with_authz(authz);
            ctx.try_insert_service(OtherStoresService::new(port.clone()))
                .unwrap();
            for mixed in [false, true] {
                for named in [false, true] {
                    let mut args = remote_args(SearchMemoriesMode::Lexical);
                    args.query = Some(hit.snippet.clone());
                    if mixed {
                        args.stores = Some(vec![ctx.engine().store_number(), 1]);
                    }
                    args.limit = if named { 3 } else { 1 };
                    args.schema_id = named.then(|| hit.schema_id.clone());
                    let answer = SearchMemoriesTool::call(ctx.clone(), args).await.unwrap();
                    assert_bounded(&answer);
                    let shown = if named {
                        &answer.memories[0]
                    } else {
                        &answer.conversations.as_ref().unwrap().turns[0]
                    };
                    assert_eq!(shown.memory, hit.handle);
                    assert!(shown.copies.is_empty());
                    let advice = answer.omitted.join(" ");
                    assert!(!advice.contains("next_cursor"), "no remote continuation");
                    assert!(!advice.contains("limit=1"));
                    let uri = shown.uri.as_deref().unwrap();
                    let found = read_recovery(&ctx, uri).await;
                    assert_eq!(found[0].memory, hit.handle.to_string());
                    assert_eq!(found[0].body.as_deref(), Some("moonstone"));
                    assert!(advice.contains(prefix));
                    let recovered = read_recovery(&ctx, &advice).await;
                    assert_eq!(recovered.len(), hit.copies.len());
                    for copy in &hit.copies {
                        let row = recovered
                            .iter()
                            .find(|row| row.memory == copy.memory.to_string())
                            .unwrap();
                        assert_eq!(row.body.as_deref(), Some("moonstone"));
                        assert_eq!(
                            row.turn.as_ref().unwrap().conversation_id,
                            copy.conversation_id
                        );
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn remote_copy_recovery_names_the_issuing_store_when_denied_or_too_large() {
        for read in [true, false] {
            let hit = remote_message_with_copies(if read { 1000 } else { 2 });
            let port = Arc::new(CapturingStore::new(Ok(RemoteSearchResult {
                hits: vec![hit.clone()],
                degraded_to_lexical: false,
                neighbor_edges: Vec::new(),
            })));
            let mut ctx = scoped_ctx(read);
            ctx.try_insert_service(OtherStoresService::new(port.clone()))
                .unwrap();
            let mut args = remote_args(SearchMemoriesMode::Lexical);
            args.query = Some(hit.snippet.clone());
            args.limit = 1;
            let answer = SearchMemoriesTool::call(ctx, args).await.unwrap();
            assert_bounded(&answer);
            let advice = answer.omitted.join(" ");
            assert!(advice.contains("store 1") && advice.contains("directly"));
            assert!(!advice.contains("next_cursor"));
            if read {
                assert!(
                    advice.contains(&format!("proxiima://memories?ids={}", hit.copies[0].memory))
                );
                assert!(advice.contains("1000"));
            } else {
                assert!(
                    !serde_json::to_string(&answer)
                        .unwrap()
                        .contains("proxiima://")
                );
            }
        }
    }

    #[tokio::test]
    async fn remote_copy_recovery_survives_a_whole_displaced_preview_beside_local_hits() {
        let ctx = scoped_ctx(true);
        let args = super::args(SearchMemoriesMode::Lexical);
        let mut page = page_from(super::super::pagination::keyset(
            vec![super::ranked_row(1, 2, 0.6), super::ranked_row(1, 1, 0.5)],
            args.order(),
            args.time_basis,
            1,
            false,
            None,
            None,
        ));
        let hit = remote_message_with_copies(2);
        let version = hit.handle;
        let copy = hit.copies[1].memory;
        page.turns = Some(OnlyPage {
            hits: vec![Listed::new(super::super::remote_hit_output(
                page.asker, 1, hit, false, 1,
            ))],
            has_more: false,
        });
        let answer = page.answer(&ctx, &args).await.unwrap();
        assert_bounded(&answer);
        assert!(answer.conversations.as_ref().unwrap().turns.is_empty());
        let advice = answer.omitted.join(" ");
        assert!(advice.contains("proxiima://memories?ids="));
        for id in [version, copy] {
            assert!(advice.contains(&id.to_string()));
        }
        let next = super::decode_cursor(answer.next_cursor.as_deref().unwrap(), "binding").unwrap();
        assert_eq!(next.keyset().unwrap().seen(), 1);
    }

    /// The copies another store joined are listed, a link of one belongs to
    /// the answer, and they count among the rows that store read.
    #[tokio::test]
    async fn the_copies_another_store_joined_count_as_its_turns() {
        // A `limit` of one reads four rows of the turns.
        for (copies, more) in [(2, false), (3, true)] {
            let turn = remote_turn(1, copies);
            let edge = RemoteEdge {
                source: crate::new_memory_uuid(1),
                target: RemoteEdgeTarget::Visible(turn.copies[1].memory),
                kind: crate::EdgeKind::Origin,
            };
            let port = Arc::new(CapturingStore::new(Ok(RemoteSearchResult {
                hits: vec![turn.clone()],
                degraded_to_lexical: false,
                neighbor_edges: vec![edge],
            })));
            let mut request = remote_args(SearchMemoriesMode::Lexical);
            request.limit = 1;
            request.neighbor_edges = crate::NeighborEdges::Structural;
            let output = SearchMemoriesTool::call(remote_ctx(&port), request)
                .await
                .expect("the search is answered");
            let turns = output.conversations.expect("the turns stand apart");
            assert_eq!(turns.turns[0].copies, turn.copies);
            assert_eq!(turns.has_more, more, "{copies} copies");
            assert_eq!(output.unanswered, Some(Vec::new()));
            assert_eq!(output.neighbor_edges.len(), 1);
            assert_eq!(
                output.neighbor_edges[0].target,
                turn.copies[1].memory.to_string()
            );
        }
    }

    #[tokio::test]
    async fn a_stores_edges_need_its_own_endpoint_after_the_byte_cut() {
        let ctx = scoped_ctx(true);
        let mut args = super::args(SearchMemoriesMode::Lexical);
        args.limit = 2;
        args.include_body = true;
        args.neighbor_edges = crate::NeighborEdges::Structural;
        let request = RemoteSearch {
            include_body: true,
            neighbor_edges: args.neighbor_edges,
            ..remote_request(args.limit, args.order())
        };
        for large in [false, true] {
            let mut local = local_hit();
            local.kind = EntityKind::Perspective;
            local.body = Some(format!("needle {}", "a".repeat(3993)));
            local.body_truncated = false;
            let mut remote = remote_hit(1);
            remote.kind = EntityKind::Perspective;
            remote.body = Some(RemoteBody {
                text: format!("needle {}", "🌊".repeat(if large { 7800 } else { 1 })),
                truncated: false,
            });
            let id = remote.handle;
            let target = local.memory;
            let edge = RemoteEdge {
                source: id,
                target: RemoteEdgeTarget::Visible(target),
                kind: crate::EdgeKind::Reference,
            };
            let service =
                OtherStoresService::new(Arc::new(CapturingStore::new(Ok(RemoteSearchResult {
                    hits: vec![remote],
                    degraded_to_lexical: false,
                    neighbor_edges: vec![edge, edge],
                }))));
            let mut page = page_of(super::super::remote_only_output(&args, true), Vec::new());
            page.memories.push(Listed::new(local));
            page.ask_stores(&ctx, &service, &[1], &request, None).await;
            assert_eq!(page.memories.len(), 2);
            let answer = page.answer(&ctx, &args).await.unwrap();
            assert_bounded(&answer);
            assert_eq!(answer.memories[0].memory, target);
            if large {
                assert_eq!(answer.memories.len(), 1);
                assert!(answer.omitted.join(" ").contains(&id.to_string()));
                assert!(answer.neighbor_edges.is_empty());
            } else {
                assert_eq!(answer.memories[1].memory, id);
                assert_eq!(answer.neighbor_edges.len(), 1);
                assert_eq!(answer.neighbor_edges[0].source, id.to_string());
                assert_eq!(answer.neighbor_edges[0].target, target.to_string());
            }
        }
    }

    #[tokio::test]
    async fn a_stores_edges_follow_its_copy_only_while_the_preview_survives() {
        let ctx = scoped_ctx(true);
        let mut args = super::args(SearchMemoriesMode::Lexical);
        args.limit = 1;
        args.neighbor_edges = crate::NeighborEdges::Structural;
        let mut request = remote_request(1, args.order());
        request.neighbor_edges = args.neighbor_edges;
        request.exclude_schema_ids.push("core/utterance-v1".into());
        let turns = RemoteSearch {
            schema_id: Some("core/utterance-v1".into()),
            exclude_schema_ids: Vec::new(),
            limit: 4,
            ..request.clone()
        };
        for large in [false, true] {
            let note = local_hit();
            let id = note.memory;
            let mut turn = remote_turn(1, 1);
            turn.turn.as_mut().unwrap().said_at = turn.occurred_at;
            if large {
                turn.copies[0].conversation_id = "🌊".repeat(9000);
            }
            let copy = turn.copies[0].memory;
            let edge = RemoteEdge {
                source: id,
                target: RemoteEdgeTarget::Visible(copy),
                kind: crate::EdgeKind::Reference,
            };
            let service =
                OtherStoresService::new(Arc::new(CapturingStore::new(Ok(RemoteSearchResult {
                    hits: vec![turn],
                    degraded_to_lexical: false,
                    neighbor_edges: vec![edge],
                }))));
            let mut page = page_of(super::super::remote_only_output(&args, true), Vec::new());
            page.memories.push(Listed::new(note));
            page.turns = Some(OnlyPage::default());
            page.ask_stores(&ctx, &service, &[1], &request, Some((turns.clone(), 1)))
                .await;
            let answer = page.answer(&ctx, &args).await.unwrap();
            assert_bounded(&answer);
            assert_eq!(answer.memories[0].memory, id);
            let preview = answer.conversations.unwrap();
            if large {
                assert!(preview.turns.is_empty() && preview.has_more);
                assert!(answer.omitted.join(" ").contains(&copy.to_string()));
                assert!(answer.neighbor_edges.is_empty());
            } else {
                assert_eq!(preview.turns[0].copies[0].memory, copy);
                assert_eq!(answer.neighbor_edges.len(), 1);
                assert_eq!(answer.neighbor_edges[0].target, copy.to_string());
            }
        }
    }

    #[tokio::test]
    async fn a_stores_edges_are_deduplicated_after_each_store_checks_its_hits() {
        let ctx = scoped_ctx(true);
        let mut args = super::args(SearchMemoriesMode::Lexical);
        args.include_body = true;
        args.order = Some(SearchOrder::Recency);
        args.neighbor_edges = crate::NeighborEdges::Structural;
        for (limit, both) in [(1, false), (1, true), (2, false), (2, true)] {
            args.limit = limit;
            let mut local = local_hit();
            local.body = Some("🌊".repeat(4000));
            local.body_truncated = false;
            let mut remote = remote_hit(1);
            remote.occurred_at = Some(local.created_at + time::Duration::days(1));
            let id = remote.handle;
            let source = local.memory;
            let mut page = page_of(super::super::remote_only_output(&args, true), Vec::new());
            page.memories.push(Listed::new(local));
            // At limit two, both hits initially fit. Their edges force a
            // second measurement. A duplicate from the surviving issuer
            // must still be available after the local hit goes.
            page.edges.local.push(local_reference(source, id));
            page.edges
                .local
                .extend((1..200).map(|_| local_reference(source, crate::new_memory_uuid(0))));
            let also_remote = RemoteEdge {
                source,
                target: RemoteEdgeTarget::Visible(id),
                kind: crate::EdgeKind::Reference,
            };
            let request = RemoteSearch {
                include_body: true,
                neighbor_edges: args.neighbor_edges,
                ..remote_request(limit, args.order())
            };
            merge_store_hits(
                &mut page,
                vec![(
                    1,
                    RemoteSearchResult {
                        hits: vec![remote],
                        degraded_to_lexical: false,
                        neighbor_edges: if both { vec![also_remote] } else { Vec::new() },
                    },
                )],
                &request,
                ctx.engine().store_number(),
            );
            assert_eq!(page.memories.len(), limit as usize);
            let answer = page.answer(&ctx, &args).await.unwrap();
            assert_bounded(&answer);
            assert_eq!(answer.memories.len(), 1);
            assert_eq!(answer.memories[0].memory, id);
            assert_eq!(answer.neighbor_edges.len(), usize::from(both));
        }
    }

    #[tokio::test]
    async fn a_stores_edges_recheck_the_endpoint_after_copies_are_shortened() {
        let turn = remote_message_with_copies(2);
        let id = turn.handle;
        let copy = turn.copies[0].memory;
        let edge = |target| RemoteEdge {
            source: copy,
            target: RemoteEdgeTarget::Visible(target),
            kind: crate::EdgeKind::Read,
        };
        let port = Arc::new(CapturingStore::new(Ok(RemoteSearchResult {
            hits: vec![turn],
            degraded_to_lexical: false,
            neighbor_edges: vec![edge(crate::new_memory_uuid(0)), edge(id)],
        })));
        let mut args = remote_args(SearchMemoriesMode::Lexical);
        args.neighbor_edges = crate::NeighborEdges::All;
        args.schema_id = Some("core/utterance-v1".into());
        let answer = SearchMemoriesTool::call(remote_ctx(&port), args)
            .await
            .unwrap();
        assert_bounded(&answer);
        assert!(answer.memories[0].copies.is_empty());
        assert!(answer.omitted.join(" ").contains(&copy.to_string()));
        assert_eq!(answer.neighbor_edges.len(), 1);
        assert_eq!(answer.neighbor_edges[0].source, copy.to_string());
        assert_eq!(answer.neighbor_edges[0].target, id.to_string());
    }

    #[tokio::test]
    async fn a_stores_edges_follow_its_own_surviving_hits() {
        for neighbor_edges in [crate::NeighborEdges::Structural, crate::NeighborEdges::None] {
            let local = local_hit();
            let local_id = local.memory;
            let (first, second) = (remote_hit(1), remote_hit(1));
            let (first_id, second_id) = (first.handle, second.handle);
            let edge = |source, target| RemoteEdge {
                source,
                target,
                kind: crate::EdgeKind::Reference,
            };
            let mut page = page_of(
                SearchMemoriesOutput {
                    mode: Some(SearchMode::Lexical),
                    degraded_to_lexical: false,
                    ranking: SearchRanking::Score,
                    memories: Vec::new(),
                    conversations: None,
                    neighbor_edges: Vec::new(),
                    next_cursor: None,
                    has_more: false,
                    unanswered: None,
                    inventory_unanswered: None,
                    unsearched_spaces: Vec::new(),
                    omitted: Vec::new(),
                },
                vec![local],
            );
            let request = RemoteSearch {
                neighbor_edges,
                ..remote_request(2, SearchOrder::Relevance)
            };
            merge_store_hits(
                &mut page,
                vec![(
                    1,
                    RemoteSearchResult {
                        hits: vec![first, second],
                        degraded_to_lexical: false,
                        neighbor_edges: vec![
                            edge(first_id, RemoteEdgeTarget::Redacted),
                            edge(second_id, RemoteEdgeTarget::Visible(first_id)),
                            edge(second_id, RemoteEdgeTarget::Redacted),
                            edge(second_id, RemoteEdgeTarget::Visible(local_id)),
                        ],
                    },
                )],
                &request,
                0,
            );
            let mut args = super::args(SearchMemoriesMode::Lexical);
            args.limit = request.limit;
            args.neighbor_edges = neighbor_edges;
            let output = page.answer(&scoped_ctx(true), &args).await.unwrap();
            assert_bounded(&output);
            let mut kept: Vec<_> = output.memories.iter().map(|hit| hit.memory).collect();
            let mut expected_kept = vec![local_id, first_id];
            kept.sort_unstable();
            expected_kept.sort_unstable();
            assert_eq!(kept, expected_kept, "the limit cuts `second`");
            let edges: Vec<_> = output
                .neighbor_edges
                .iter()
                .map(|edge| (edge.source.clone(), edge.target.clone(), edge.kind))
                .collect();
            let expected = if neighbor_edges.is_enabled() {
                // Out of and into a kept hit of store 1 stay; an edge of the
                // cut hit, and store 1's edge onto store 0's hit, go.
                vec![
                    (
                        first_id.to_string(),
                        "redacted target".to_owned(),
                        crate::EdgeKind::Reference,
                    ),
                    (
                        second_id.to_string(),
                        first_id.to_string(),
                        crate::EdgeKind::Reference,
                    ),
                ]
            } else {
                Vec::new()
            };
            assert_eq!(edges, expected);
        }
    }

    #[tokio::test]
    async fn invalid_remote_only_timestamps_are_refused_before_any_port_call() {
        for (since, until, field) in [
            (Some("not-a-time".into()), None, "since"),
            (None, Some("not-a-time".into()), "until"),
        ] {
            let port = Arc::new(CapturingStore::new(Ok(RemoteSearchResult {
                hits: Vec::new(),
                degraded_to_lexical: false,
                neighbor_edges: Vec::new(),
            })));
            let mut request = remote_args(SearchMemoriesMode::Lexical);
            request.since = since;
            request.until = until;
            let result = SearchMemoriesTool::call(remote_ctx(&port), request).await;
            assert!(
                matches!(result, Err(crate::ToolError::InvalidInput(message)) if message.contains(field))
            );
            assert_eq!(port.listings.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert!(port.requests.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn remote_fallback_is_reported_with_empty_or_capped_hits() {
        let first = remote_hit(1);
        let first_id = first.handle;
        for hits in [Vec::new(), vec![first, remote_hit(1)]] {
            let expected = hits.len().min(1);
            let port = Arc::new(CapturingStore::new(Ok(RemoteSearchResult {
                hits,
                degraded_to_lexical: true,
                neighbor_edges: Vec::new(),
            })));
            let mut request = remote_args(SearchMemoriesMode::Hybrid);
            request.limit = 1;
            let result = SearchMemoriesTool::call(remote_ctx(&port), request)
                .await
                .unwrap();
            assert_eq!(result.memories.len(), expected);
            if let Some(hit) = result.memories.first() {
                assert_eq!(hit.memory, first_id);
            }
            assert!(result.degraded_to_lexical);
            assert_eq!(result.unanswered, Some(Vec::new()));
            // The memories, and the turns apart.
            assert_eq!(port.requests.lock().unwrap().len(), 2);
        }
    }

    #[tokio::test]
    async fn unsupported_remote_search_is_unanswered_without_a_weaker_retry() {
        let port = Arc::new(CapturingStore::new(Err(
            OtherStoresError::UnsupportedSearch("all-tag matching".into()),
        )));
        let mut request = remote_args(SearchMemoriesMode::Hybrid);
        request.tags = vec!["rust".into(), "guide".into()];
        request.tag_match = TagMatch::All;
        let result = SearchMemoriesTool::call(remote_ctx(&port), request)
            .await
            .unwrap();
        assert_eq!(
            result.unanswered,
            Some(vec![UnansweredStore {
                store: 1,
                why: "store cannot honor search: all-tag matching".into(),
            }])
        );
        assert!(result.memories.is_empty());
        let requests = port.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].tag_match, TagMatch::All);
        assert_eq!(requests[0].tags, ["guide", "rust"]);
    }

    struct TwoStores(String);

    async fn partial_search(reason: &str) -> SearchMemoriesOutput {
        let mut ctx = scoped_ctx(true);
        ctx.try_insert_service(OtherStoresService::new(Arc::new(TwoStores(reason.into()))))
            .expect("service slot is empty");
        let mut request = remote_args(SearchMemoriesMode::Lexical);
        request.stores = Some(vec![1, 2]);
        request.include_body = true;
        request.neighbor_edges = crate::NeighborEdges::Structural;
        SearchMemoriesTool::call(ctx, request).await.unwrap()
    }

    #[tokio::test]
    async fn unsupported_body_or_edges_leave_one_store_unanswered() {
        let output = partial_search("body and edges").await;
        assert_eq!(output.memories.len(), 1);
        assert_eq!(output.memories[0].store, Some(2));
        assert_eq!(
            output.unanswered,
            Some(vec![UnansweredStore {
                store: 1,
                why: "store cannot honor search: body and edges".into(),
            }])
        );
    }

    #[tokio::test]
    async fn oversized_store_errors_keep_the_healthy_hit_and_failed_store() {
        for reason in ["x".repeat(33000), "💡\u{1}".repeat(3500)] {
            let output = partial_search(&reason).await;
            assert_bounded(&output);
            assert_eq!(output.memories.len(), 1);
            let hit = &output.memories[0];
            assert_eq!(hit.store, Some(2));
            assert_eq!(hit.uri, Some(format!("proxiima://memory/{}", hit.memory)));
            let failed = output.unanswered.unwrap();
            assert_eq!(failed.len(), 1);
            assert_eq!(failed[0].store, 1);
            assert!(failed[0].why.starts_with("store cannot honor search: "));
            assert!(failed[0].why.ends_with('…'));
            assert!(serde_json::to_vec(&failed[0].why).unwrap().len() <= 512);
            let advice = output.omitted.join(" ");
            assert!(advice.contains("unanswered") && advice.contains("shortened"));
        }
    }

    #[tokio::test]
    async fn a_long_reason_is_preserved_when_the_page_fits() {
        let reason = "💡".repeat(1000);
        let answer = partial_search(&reason).await;
        assert_bounded(&answer);
        let failures = answer.unanswered.unwrap();
        assert_eq!(
            failures[0].why,
            format!("store cannot honor search: {reason}")
        );
        assert!(!answer.omitted.join(" ").contains("shortened"));
    }

    #[tokio::test]
    async fn oversized_store_errors_spare_short_reasons_and_local_answers() {
        let args = super::args(SearchMemoriesMode::Lexical);
        let mut page = page_of(super::super::remote_only_output(&args, true), Vec::new());
        let local = local_hit();
        let id = local.memory;
        page.memories.push(Listed::new(local));
        page.name_unanswered(1, "deadline exceeded".into());
        for store in 2..=128 {
            page.name_unanswered(store, "⚠".repeat(170));
        }
        let answer = page.answer(&scoped_ctx(false), &args).await.unwrap();
        assert_bounded(&answer);
        assert_eq!(answer.memories[0].memory, id);
        let failed = answer.unanswered.unwrap();
        assert_eq!(failed.len(), 128);
        assert_eq!(failed[0].store, 1);
        assert_eq!(failed[0].why, "deadline exceeded");
        for (store, failure) in (2..=128).zip(&failed[1..]) {
            assert_eq!(failure.store, store);
            assert!(failure.why.starts_with('⚠') && failure.why.ends_with('…'));
        }
    }

    impl OtherStores for TwoStores {
        fn stores<'a>(
            &'a self,
            _caller: StoreCaller<'a>,
        ) -> BoxFuture<'a, Result<Vec<StoreInfo>, OtherStoresError>> {
            Box::pin(async {
                Ok(vec![
                    StoreInfo {
                        number: 1,
                        name: "wiki".into(),
                        description: "Team wiki pages".into(),
                        schema_ids: Vec::new(),
                    },
                    StoreInfo {
                        number: 2,
                        name: "crm".into(),
                        description: "Customer records".into(),
                        schema_ids: Vec::new(),
                    },
                ])
            })
        }
        fn search<'a>(
            &'a self,
            _caller: StoreCaller<'a>,
            store: u16,
            _args: &'a RemoteSearch,
        ) -> BoxFuture<'a, Result<RemoteSearchResult, OtherStoresError>> {
            Box::pin(async move {
                if store == 1 {
                    return Err(OtherStoresError::UnsupportedSearch(self.0.clone()));
                }
                Ok(RemoteSearchResult {
                    hits: vec![remote_hit(2)],
                    degraded_to_lexical: false,
                    neighbor_edges: Vec::new(),
                })
            })
        }
        fn read<'a>(
            &'a self,
            _caller: StoreCaller<'a>,
            _handle: uuid::Uuid,
            _at: crate::storage_ports::other_stores::ReadAt,
        ) -> BoxFuture<'a, Result<RemoteRead, OtherStoresError>> {
            Box::pin(async { Ok(RemoteRead::NotFound) })
        }
    }

    fn static_schema() -> serde_json::Value {
        crate::catalog::schema::mcp_tool_schema::<super::super::SearchMemoriesArgs>().schema
    }

    async fn caller_input_schema(ctx: &crate::ToolCtx, tool: &str) -> serde_json::Value {
        let stores = super::super::super::readable_stores(ctx).await;
        stores
            .expect("a valid inventory")
            .map_or_else(static_schema, |stores| {
                super::super::super::render_stores(tool, static_schema(), &stores)
            })
    }

    #[tokio::test]
    async fn without_a_port_the_schema_is_the_static_one() {
        let ctx = super::super::super::memory_spaces::test_ctx::ctx_for(
            crate::UserId::new(uuid::Uuid::now_v7()),
            Vec::new(),
        );
        let schema = static_schema();
        assert!(schema["properties"].get("stores").is_none(), "{schema}");
        assert_eq!(
            caller_input_schema(&ctx, SearchMemoriesTool::NAME).await,
            schema
        );
    }

    #[tokio::test]
    async fn with_a_port_stores_is_an_enum_of_the_callers_stores() {
        let mut ctx = super::super::super::memory_spaces::test_ctx::ctx_for(
            crate::UserId::new(uuid::Uuid::now_v7()),
            Vec::new(),
        );
        ctx.try_insert_service(OtherStoresService::new(Arc::new(TwoStores(String::new()))))
            .expect("the fixture context holds no service");
        let schema = caller_input_schema(&ctx, SearchMemoriesTool::NAME).await;
        let stores = &schema["properties"]["stores"];
        assert_eq!(stores["type"], "array");
        assert_eq!(stores["items"]["enum"], serde_json::json!([0, 1, 2]));
        assert_eq!(stores["items"]["oneOf"][1]["const"], 1);
        assert_eq!(
            stores["items"]["oneOf"][1]["description"],
            "Team wiki pages"
        );
        let prose = stores["description"].as_str().expect("description");
        assert!(prose.contains("`2` (crm): Customer records"), "{prose}");
        // Everything else is the static schema.
        let mut without = schema.clone();
        without["properties"]
            .as_object_mut()
            .expect("props")
            .remove("stores");
        assert_eq!(without, static_schema());
        let recall = caller_input_schema(&ctx, crate::protocol::tool::CORE_RECALL).await;
        assert_eq!(recall["properties"]["stores"]["items"], stores["items"]);
        let elsewhere = caller_input_schema(&ctx, crate::protocol::tool::CORE_REMEMBER).await;
        assert_eq!(elsewhere, static_schema());
    }
}

#[test]
fn effective_weight_matches_ledger_vectors() {
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../../tests/ledger_vectors.json")).unwrap();
    let rows = vectors["Proxiima.Search.keepSemanticWeight"]
        .as_array()
        .unwrap();
    for row in rows {
        let mode = match row["in"][0].as_str() {
            Some("lexical") => SearchMode::Lexical,
            Some("semantic") => SearchMode::Semantic,
            Some("hybrid") => SearchMode::Hybrid,
            other => panic!("unexpected search mode {other:?}"),
        };
        let requested = row["in"][1].as_bool().unwrap().then_some(0.75);
        let expected = row["out"].as_bool().unwrap().then_some(0.75);
        assert_eq!(
            super::weight_for_effective_mode(requested, mode),
            expected,
            "{row}"
        );
    }
}

#[test]
fn degradation_warning_matches_ledger_vectors() {
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../../tests/ledger_vectors.json")).unwrap();
    let rows = vectors["Proxiima.Search.warnsOnLexicalDegradation"]
        .as_array()
        .unwrap();
    for row in rows {
        let mode = serde_json::from_value(row["in"][0].clone()).unwrap();
        let no_rows = row["in"][1].as_bool().unwrap();
        let positive_similarity = row["in"][2].as_bool().unwrap();
        assert_eq!(
            degraded_to_lexical(mode, no_rows, positive_similarity),
            row["out"].as_bool().unwrap(),
            "{row}",
        );
    }
}

#[test]
fn relevance_order_matches_ledger_vectors() {
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../../tests/ledger_vectors.json")).unwrap();
    let rows = vectors["Proxiima.Search.relevanceOrder"]
        .as_array()
        .unwrap();
    for row in rows {
        let lanes = match row["in"][0].as_str() {
            Some("single") => vec![lane(1, None)],
            Some("equalScale") => vec![lane(1, Some("same")), lane(2, Some("same"))],
            Some("unequalScale") => vec![lane(1, Some("first")), lane(2, Some("second"))],
            other => panic!("unexpected search lanes {other:?}"),
        };
        let expected = match row["out"].as_str() {
            Some("score") => super::SearchRanking::Score,
            Some("perLaneRank") => super::SearchRanking::Rank,
            other => panic!("unexpected relevance order {other:?}"),
        };
        assert_eq!(super::ranking_for(&statements(lanes)), expected, "{row}");
    }
}

/// Neighbor edges are hydrated per hit Owner from the final page, so holding
/// hits and authorization fixed while changing only embedding-route grouping
/// (one grouped statement vs two split statements) produces identical neighbor
/// edges and never exposes an inbound pin from another selected Owner.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn neighbor_edges_are_invariant_to_statement_grouping() {
    use crate::embedding::BoundEmbeddingClient;

    #[derive(Debug)]
    struct NamedConstEmbedding(&'static str);

    #[async_trait::async_trait]
    impl crate::embedding::EmbeddingClient for NamedConstEmbedding {
        async fn embed(&self, _text: &str) -> Result<Vec<f32>, crate::embedding::LlmError> {
            Ok(vec![0.5; 384])
        }
        fn model_id(&self) -> &'static str {
            self.0
        }
        fn dim(&self) -> usize {
            384
        }
    }

    fn edge_tuples(edges: &[super::NeighborEdge]) -> Vec<(&str, &str, crate::EdgeKind)> {
        edges
            .iter()
            .map(|edge| (edge.source.as_str(), edge.target.as_str(), edge.kind))
            .collect()
    }

    let owner_a = lane(1, None).space.owner;
    let owner_b = lane(2, None).space.owner;
    let hit_a = MemoryId::new(uuid::Uuid::from_u128(100));
    let pin_from_a = MemoryId::new(uuid::Uuid::from_u128(101));
    let pin_from_b = MemoryId::new(uuid::Uuid::from_u128(201));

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
        Arc::new(crate::engine::storage_port_tests::ReadOnlyFake {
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
                lexical_score: 0.0,
                similarity_score: 0.9,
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
    let make_search = || {
        let mut search = args(SearchMemoriesMode::Semantic);
        search.spaces = vec!["current".into(), owner_b.into_inner().to_string()];
        search.neighbor_edges = crate::NeighborEdges::Structural;
        search
    };

    // 1. Grouped: both Owners share one model and identical query vector -> 1 statement.
    let grouped_read = make_read();
    let grouped_router = crate::test_fixtures::TestEmbeddingRouter::default();
    let shared_client =
        BoundEmbeddingClient::bind(Arc::new(NamedConstEmbedding("shared-384"))).expect("384");
    grouped_router.set_owner(owner_a, Some(shared_client.clone()));
    grouped_router.set_owner(owner_b, Some(shared_client));
    let grouped_engine = search_engine(
        crate::SpiiceRegistry::new(),
        crate::StoragePorts::rejecting_with_memory_read(grouped_read.clone()),
        grouped_router,
    );
    let grouped_ctx = crate::test_fixtures::tool_ctx_on(
        owner_a,
        authz.clone(),
        grouped_engine,
        SpiiceServices::default(),
        ToolCaller::new("test", "test", "0"),
    );
    let grouped_out = <super::SearchMemoriesTool as Tool>::call(grouped_ctx, make_search())
        .await
        .expect("grouped search");
    assert_eq!(
        grouped_read.searched.lock().unwrap().len(),
        1,
        "grouped search ran one statement"
    );

    // 2. Split: distinct models -> 2 statements, same hits and authorization.
    let split_read = make_read();
    let split_router = crate::test_fixtures::TestEmbeddingRouter::default();
    split_router.set_owner(
        owner_a,
        Some(BoundEmbeddingClient::bind(Arc::new(NamedConstEmbedding("model-a"))).expect("384")),
    );
    split_router.set_owner(
        owner_b,
        Some(BoundEmbeddingClient::bind(Arc::new(NamedConstEmbedding("model-b"))).expect("384")),
    );
    let split_engine = search_engine(
        crate::SpiiceRegistry::new(),
        crate::StoragePorts::rejecting_with_memory_read(split_read.clone()),
        split_router,
    );
    let split_ctx = crate::test_fixtures::tool_ctx_on(
        owner_a,
        authz,
        split_engine,
        SpiiceServices::default(),
        ToolCaller::new("test", "test", "0"),
    );
    let split_out = <super::SearchMemoriesTool as Tool>::call(split_ctx, make_search())
        .await
        .expect("split search");
    assert_eq!(
        split_read.searched.lock().unwrap().len(),
        2,
        "split search ran two statements"
    );

    assert_eq!(
        edge_tuples(&grouped_out.neighbor_edges),
        edge_tuples(&split_out.neighbor_edges),
        "neighbor edges must be invariant to statement grouping"
    );
    let edge_sources: Vec<&str> = grouped_out
        .neighbor_edges
        .iter()
        .map(|edge| edge.source.as_str())
        .collect();
    assert_eq!(
        edge_sources,
        vec![pin_from_a.into_inner().to_string()],
        "only Owner A's own inbound pin appears; Owner B's pin never leaks into A's hit"
    );
    assert_eq!(
        *grouped_read.neighbor_read_owners.lock().unwrap(),
        vec![vec![owner_a]],
        "grouped neighbor read stays scoped to the hit's Owner"
    );
    assert_eq!(
        *split_read.neighbor_read_owners.lock().unwrap(),
        vec![vec![owner_a]],
        "split neighbor read stays scoped to the hit's Owner"
    );
}

/// A default `hybrid` search that degrades completely to lexical (either
/// because no router is installed or because the embedding provider failed on
/// page one) must emit a stateless cursor bound to the degraded lexical plan
/// that continues cleanly on a separate `Engine` without re-calling the
/// embedding provider — even if the provider has recovered on replica B.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn fully_degraded_hybrid_cursor_continues_across_independent_engines() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::embedding::BoundEmbeddingClient;
    use crate::verbs::query::{EntityKind, MemorySearchResult};

    #[derive(Debug)]
    struct FailingEmbedding;

    #[async_trait::async_trait]
    impl crate::embedding::EmbeddingClient for FailingEmbedding {
        async fn embed(&self, _text: &str) -> Result<Vec<f32>, crate::embedding::LlmError> {
            Err(crate::embedding::LlmError::retryable("outage"))
        }
        fn model_id(&self) -> &'static str {
            "recovered-384"
        }
        fn dim(&self) -> usize {
            384
        }
    }

    #[derive(Debug)]
    struct CountingHealthyEmbedding(AtomicUsize);

    #[async_trait::async_trait]
    impl crate::embedding::EmbeddingClient for CountingHealthyEmbedding {
        async fn embed(&self, _text: &str) -> Result<Vec<f32>, crate::embedding::LlmError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(vec![0.5; 384])
        }
        fn model_id(&self) -> &'static str {
            "recovered-384"
        }
        fn dim(&self) -> usize {
            384
        }
    }

    #[derive(Debug)]
    struct FailingRouteGateway;

    #[async_trait::async_trait]
    impl crate::embedding::EmbeddingRouter for FailingRouteGateway {
        async fn route(
            &self,
            _owner: &crate::OwnerId,
        ) -> Result<crate::embedding::EmbeddingRoute, crate::embedding::EmbeddingRouteError>
        {
            Err(crate::embedding::EmbeddingRouteError::new(
                "gateway unavailable",
            ))
        }
    }

    #[derive(Debug)]
    struct CountingHealthyRouter {
        lookups: AtomicUsize,
        client: BoundEmbeddingClient,
    }

    #[async_trait::async_trait]
    impl crate::embedding::EmbeddingRouter for CountingHealthyRouter {
        async fn route(
            &self,
            _owner: &crate::OwnerId,
        ) -> Result<crate::embedding::EmbeddingRoute, crate::embedding::EmbeddingRouteError>
        {
            self.lookups.fetch_add(1, Ordering::SeqCst);
            Ok(crate::embedding::EmbeddingRoute::current(
                self.client.clone(),
            ))
        }
    }

    let owner = lane(1, None).space.owner;
    let id1 = uuid::Uuid::from_u128(101);
    let id2 = uuid::Uuid::from_u128(102);
    let rows = vec![
        MemorySearchResult {
            series: uuid::Uuid::nil(),
            is_current: true,
            memory_id: MemoryId::new(id1),
            owner_id: owner,
            writer: crate::WriterAttribution {
                by: owner.into_inner(),
                via: None,
            },
            kind: EntityKind::Fact,
            schema_id: crate::SchemaId::new("core/agent-note-v1".into()),
            created_at: time::OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(20),
            occurred_at: None,
            snippet: "needle one".into(),
            score: 0.9,
            lexical_score: 0.9,
            similarity_score: 0.0,
        },
        MemorySearchResult {
            series: uuid::Uuid::nil(),
            is_current: true,
            memory_id: MemoryId::new(id2),
            owner_id: owner,
            writer: crate::WriterAttribution {
                by: owner.into_inner(),
                via: None,
            },
            kind: EntityKind::Fact,
            schema_id: crate::SchemaId::new("core/agent-note-v1".into()),
            created_at: time::OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(10),
            occurred_at: None,
            snippet: "needle two".into(),
            score: 0.5,
            lexical_score: 0.5,
            similarity_score: 0.0,
        },
    ];
    let read = Arc::new(crate::engine::storage_port_tests::ReadOnlyFake {
        search_rows: rows,
        ..Default::default()
    });
    let authz = crate::AuthzContext::for_subject(owner.as_user(), crate::AuthPath::HostBearer);

    // Replica A has an embedding route whose provider fails on page 1 ->
    // hybrid degrades completely to lexical and mints a stateless cursor.
    let failing_router = crate::test_fixtures::TestEmbeddingRouter::default();
    failing_router.set_owner(
        owner,
        Some(BoundEmbeddingClient::bind(Arc::new(FailingEmbedding)).expect("384")),
    );
    let engine_a = search_engine(
        crate::SpiiceRegistry::new(),
        crate::StoragePorts::rejecting_with_memory_read(read.clone()),
        failing_router,
    );
    let ctx_a = crate::test_fixtures::tool_ctx_on(
        owner,
        authz.clone(),
        engine_a,
        SpiiceServices::default(),
        ToolCaller::new("test", "test", "0"),
    );
    let mut page1_args = args(SearchMemoriesMode::Hybrid);
    page1_args.limit = 1;
    let page1 = <super::SearchMemoriesTool as Tool>::call(ctx_a, page1_args)
        .await
        .expect("page 1 on replica A");
    assert!(page1.degraded_to_lexical);
    assert!(page1.has_more);
    assert_eq!(page1.memories.len(), 1);
    let cursor = page1.next_cursor.expect("stateless next_cursor");

    // Replica B has the same route with a HEALTHY provider (recovery / sibling
    // replica) and an empty continuation store. Page 2 must resume the
    // degraded lexical plan without calling the embedding provider at all.
    let healthy_client = Arc::new(CountingHealthyEmbedding(AtomicUsize::new(0)));
    let healthy_router = crate::test_fixtures::TestEmbeddingRouter::default();
    healthy_router.set_owner(
        owner,
        Some(BoundEmbeddingClient::bind(healthy_client.clone()).expect("384")),
    );
    let engine_b = search_engine(
        crate::SpiiceRegistry::new(),
        crate::StoragePorts::rejecting_with_memory_read(read.clone()),
        healthy_router,
    );
    let ctx_b = crate::test_fixtures::tool_ctx_on(
        owner,
        authz,
        engine_b,
        SpiiceServices::default(),
        ToolCaller::new("test", "test", "0"),
    );
    let mut page2_args = args(SearchMemoriesMode::Hybrid);
    page2_args.limit = 1;
    page2_args.cursor = Some(cursor);
    let page2 = <super::SearchMemoriesTool as Tool>::call(ctx_b, page2_args)
        .await
        .expect("page 2 on healthy replica B must continue degraded lexical plan");
    assert!(page2.degraded_to_lexical);
    assert_eq!(page2.memories.len(), 1);
    assert_eq!(
        healthy_client.0.load(Ordering::SeqCst),
        0,
        "resuming a stateless degraded-hybrid cursor must not call the embedding provider"
    );
    assert_eq!(read.searched.lock().expect("searched").len(), 2);

    // Gateway-outage recovery: Page 1 fails route lookup (absent route ->
    // lexical degradation), and Page 2 hits a replica whose route gateway AND
    // embedding provider have both recovered. Page 2 must decode the degraded
    // cursor before route lookup and make 0 route lookups and 0 embedding calls.
    let engine_outage = Arc::new(
        crate::Engine::new_or_panic_for_tests(
            crate::SpiiceRegistry::new().try_freeze().expect("freeze"),
            crate::StoragePorts::rejecting_with_memory_read(read.clone()),
        )
        .with_embedding_router(Arc::new(FailingRouteGateway)),
    );
    let ctx_outage = crate::test_fixtures::tool_ctx_on(
        owner,
        crate::AuthzContext::for_subject(owner.as_user(), crate::AuthPath::HostBearer),
        engine_outage,
        SpiiceServices::default(),
        ToolCaller::new("test", "test", "0"),
    );
    let mut outage_page1_args = args(SearchMemoriesMode::Hybrid);
    outage_page1_args.limit = 1;
    let outage_page1 = <super::SearchMemoriesTool as Tool>::call(ctx_outage, outage_page1_args)
        .await
        .expect("page 1 degrades cleanly on gateway outage");
    assert!(outage_page1.degraded_to_lexical);
    let outage_cursor = outage_page1.next_cursor.expect("degraded next_cursor");

    let recovered_client = Arc::new(CountingHealthyEmbedding(AtomicUsize::new(0)));
    let recovered_router = Arc::new(CountingHealthyRouter {
        lookups: AtomicUsize::new(0),
        client: BoundEmbeddingClient::bind(recovered_client.clone()).expect("384"),
    });
    let engine_recovered = Arc::new(
        crate::Engine::new_or_panic_for_tests(
            crate::SpiiceRegistry::new().try_freeze().expect("freeze"),
            crate::StoragePorts::rejecting_with_memory_read(read.clone()),
        )
        .with_embedding_router(recovered_router.clone()),
    );
    let ctx_recovered = crate::test_fixtures::tool_ctx_on(
        owner,
        crate::AuthzContext::for_subject(owner.as_user(), crate::AuthPath::HostBearer),
        engine_recovered,
        SpiiceServices::default(),
        ToolCaller::new("test", "test", "0"),
    );
    let mut outage_page2_args = args(SearchMemoriesMode::Hybrid);
    outage_page2_args.limit = 1;
    outage_page2_args.cursor = Some(outage_cursor);
    let outage_page2 = <super::SearchMemoriesTool as Tool>::call(ctx_recovered, outage_page2_args)
        .await
        .expect("page 2 must survive route gateway recovery");
    assert!(outage_page2.degraded_to_lexical);
    assert_eq!(outage_page2.memories.len(), 1);
    assert_eq!(
        recovered_router.lookups.load(Ordering::SeqCst),
        0,
        "resuming a degraded-hybrid cursor must skip route lookup"
    );
    assert_eq!(
        recovered_client.0.load(Ordering::SeqCst),
        0,
        "resuming a degraded-hybrid cursor must skip embedding"
    );
}

/// When merging statements in recency order and a full page already exists at
/// or newer than a degraded statement's `recency_resume_before` frontier, the
/// emitted cursor must advance only to the last emitted row (never jumping
/// ahead to the older scan frontier and skipping intermediate hits from other
/// statements).
#[test]
fn mixed_recency_full_page_uses_last_emitted_row_instead_of_older_resume_frontier() {
    let at = |secs: i64| time::OffsetDateTime::from_unix_timestamp(secs).expect("ts");
    let recency_row = |owner: u128, id: u128, secs: i64| {
        let mut row = ranked_row(owner, id, 0.9);
        let ts = at(secs);
        row.recency_at = ts;
        row.output.created_at = ts;
        row
    };
    let recency_cursor = |raw: Option<String>| -> (time::OffsetDateTime, MemoryId) {
        let decoded = decode_cursor(&raw.expect("expected next_cursor"), "fp").expect("cursor");
        match decoded.keyset().expect("recency keyset") {
            SearchCursor::Recency {
                recency_at,
                memory_id,
                ..
            } => (recency_at, memory_id),
            SearchCursor::Relevance { .. } => panic!("expected recency cursor"),
        }
    };

    // Page 1 (limit=1): stmt 1 returns [t=100] with has_more=true (holding t=90),
    // stmt 2 (degraded lexical) returns [] with recency_resume_before=t=80.
    let resume_80 = (at(80), MemoryId::new(uuid::Uuid::from_u128(80)));
    let (page1, has_more1, cursor1) = whole_window(super::pagination::keyset(
        vec![recency_row(1, 100, 100)],
        SearchOrder::Recency,
        super::SearchTimeBasis::Created,
        1,
        true,
        Some(resume_80),
        None,
    ));
    assert_eq!(page1.len(), 1);
    assert_eq!(page1[0].memory.as_u128(), 100);
    assert!(has_more1);
    assert_eq!(
        recency_cursor(cursor1.clone()),
        (at(100), MemoryId::new(uuid::Uuid::from_u128(100))),
        "full page must cursor at last emitted row t=100, not jump to older frontier t=80"
    );

    // Page 2 resumes strictly before t=100: stmt 1 emits its t=90 hit (exhausted),
    // stmt 2 still reports recency_resume_before=t=80.
    let after1 = decode_cursor(cursor1.as_deref().unwrap(), "fp")
        .unwrap()
        .keyset();
    let (page2, has_more2, cursor2) = whole_window(super::pagination::keyset(
        vec![recency_row(1, 90, 90)],
        SearchOrder::Recency,
        super::SearchTimeBasis::Created,
        1,
        false,
        Some(resume_80),
        after1,
    ));
    assert_eq!(page2.len(), 1);
    assert_eq!(page2[0].memory.as_u128(), 90);
    assert!(
        has_more2,
        "older degraded statement still has unscanned rows"
    );
    assert_eq!(
        recency_cursor(cursor2.clone()),
        (at(90), MemoryId::new(uuid::Uuid::from_u128(90))),
        "full page at t=90 must still cursor at t=90"
    );

    // Page 3 resumes strictly before t=90: stmt 1 is exhausted, stmt 2 emits
    // empty with scan frontier t=80 -> now cursor advances to t=80.
    let after2 = decode_cursor(cursor2.as_deref().unwrap(), "fp")
        .unwrap()
        .keyset();
    let (page3, has_more3, cursor3) = whole_window(super::pagination::keyset(
        Vec::new(),
        SearchOrder::Recency,
        super::SearchTimeBasis::Created,
        1,
        false,
        Some(resume_80),
        after2,
    ));
    assert!(page3.is_empty());
    assert!(has_more3);
    assert_eq!(recency_cursor(cursor3.clone()), resume_80);

    // Page 4 resumes strictly before t=80: stmt 2 emits its hit at t=70 and completes.
    let after3 = decode_cursor(cursor3.as_deref().unwrap(), "fp")
        .unwrap()
        .keyset();
    let (page4, has_more4, cursor4) = whole_window(super::pagination::keyset(
        vec![recency_row(2, 70, 70)],
        SearchOrder::Recency,
        super::SearchTimeBasis::Created,
        1,
        false,
        None,
        after3,
    ));
    assert_eq!(page4.len(), 1);
    assert_eq!(page4[0].memory.as_u128(), 70);
    assert!(!has_more4);
    assert!(cursor4.is_none());
}

/// Minting a continuation cursor through `core_search_memories` binds the
/// owner's resolved query wording in the production fingerprint path; changing
/// only `query_instruction` on the same engine rejects the cursor before
/// calling the embedding provider.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn a_cursor_minted_by_core_search_memories_rejects_a_reworded_route_before_embedding() {
    use crate::{BoundEmbeddingClient, EmbeddingClient};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug)]
    struct CountingEmbedding(Arc<AtomicUsize>);

    #[async_trait::async_trait]
    impl EmbeddingClient for CountingEmbedding {
        async fn embed(&self, _text: &str) -> Result<Vec<f32>, crate::embedding::LlmError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(vec![1.0; 384])
        }
        fn model_id(&self) -> &'static str {
            "worded-model"
        }
        fn dim(&self) -> usize {
            384
        }
    }

    let owner = OwnerId::new(uuid::Uuid::from_u128(99_101));
    let make_row = |id: u128, score: f32| crate::verbs::query::MemorySearchResult {
        series: uuid::Uuid::nil(),
        is_current: true,
        memory_id: MemoryId::new(uuid::Uuid::from_u128(id)),
        owner_id: owner,
        writer: crate::WriterAttribution {
            by: owner.into_inner(),
            via: None,
        },
        kind: crate::verbs::query::EntityKind::Fact,
        schema_id: crate::SchemaId::new("core/agent-note-v1".into()),
        created_at: time::OffsetDateTime::UNIX_EPOCH,
        occurred_at: None,
        snippet: format!("row {id}"),
        score,
        lexical_score: 0.0,
        similarity_score: score,
    };
    let read = Arc::new(crate::engine::storage_port_tests::ReadOnlyFake {
        search_rows: vec![make_row(1, 0.9), make_row(2, 0.8)],
        ..Default::default()
    });
    let authz = crate::AuthzContext::for_subject(owner.as_user(), crate::AuthPath::HostBearer);

    let router = Arc::new(crate::test_fixtures::TestEmbeddingRouter::default());
    let calls_before = Arc::new(AtomicUsize::new(0));
    router.set_owner(
        owner,
        Some(
            BoundEmbeddingClient::bind(Arc::new(CountingEmbedding(Arc::clone(&calls_before))))
                .expect("384"),
        ),
    );
    let engine = Arc::new(
        crate::Engine::new_or_panic_for_tests(
            crate::SpiiceRegistry::new().try_freeze().expect("freeze"),
            crate::StoragePorts::rejecting_with_memory_read(read),
        )
        .with_embedding_router(router.clone()),
    );

    let ctx1 = crate::test_fixtures::tool_ctx_on(
        owner,
        authz.clone(),
        Arc::clone(&engine),
        SpiiceServices::default(),
        ToolCaller::new("test", "test", "0"),
    );
    let mut page1_args = args(SearchMemoriesMode::Semantic);
    page1_args.limit = 1;
    let page1 = <super::SearchMemoriesTool as Tool>::call(ctx1, page1_args)
        .await
        .expect("page 1 succeeds");
    assert_eq!(calls_before.load(Ordering::SeqCst), 1);
    let cursor = page1.next_cursor.expect("page 1 minted a routed cursor");

    // Change only `query_instruction` on the same owner route (same model_id & dim).
    let calls_after = Arc::new(AtomicUsize::new(0));
    let instruction = crate::embedding::QueryInstruction::new("Query: {query}").expect("instr");
    router.set_owner(
        owner,
        Some(
            BoundEmbeddingClient::bind(Arc::new(CountingEmbedding(Arc::clone(&calls_after))))
                .expect("384")
                .with_query_instructions(
                    crate::embedding::QueryInstructions::default()
                        .with_instruction(crate::embedding::QueryTask::DEFAULT, instruction),
                ),
        ),
    );
    let ctx2 = crate::test_fixtures::tool_ctx_on(
        owner,
        authz,
        engine,
        SpiiceServices::default(),
        ToolCaller::new("test", "test", "0"),
    );
    let mut page2_args = args(SearchMemoriesMode::Semantic);
    page2_args.limit = 1;
    page2_args.cursor = Some(cursor);
    let err = <super::SearchMemoriesTool as Tool>::call(ctx2, page2_args)
        .await
        .expect_err("reworded route must reject page 1 cursor");
    assert!(
        matches!(err, ToolError::InvalidInput(ref msg) if msg.contains("does not match this query")),
        "expected cursor mismatch InvalidInput, got {err:?}"
    );
    assert_eq!(
        calls_after.load(Ordering::SeqCst),
        0,
        "reworded route must reject cursor before calling the embedding provider"
    );
}

/// Resuming a vector-scored hybrid cursor while the embedding route gateway
/// transiently fails must return retryable `ToolError::Unavailable` rather than
/// collapsing the outage into an absent route and reporting an invalid cursor;
/// once the gateway recovers, the same cursor resumes cleanly without
/// re-embedding the query.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn a_hybrid_continuation_returns_unavailable_on_transient_route_error_and_resumes_after_recovery()
 {
    use crate::{BoundEmbeddingClient, EmbeddingClient};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[derive(Debug)]
    struct CountingEmbedding(Arc<AtomicUsize>);

    #[async_trait::async_trait]
    impl EmbeddingClient for CountingEmbedding {
        async fn embed(&self, _text: &str) -> Result<Vec<f32>, crate::embedding::LlmError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(vec![1.0; 384])
        }
        fn model_id(&self) -> &'static str {
            "hybrid-model"
        }
        fn dim(&self) -> usize {
            384
        }
    }

    #[derive(Debug)]
    struct FlakyRouter {
        client: BoundEmbeddingClient,
        fail: AtomicBool,
    }

    #[async_trait::async_trait]
    impl crate::embedding::EmbeddingRouter for FlakyRouter {
        async fn route(
            &self,
            _owner: &OwnerId,
        ) -> Result<crate::embedding::EmbeddingRoute, crate::embedding::EmbeddingRouteError>
        {
            if self.fail.load(Ordering::SeqCst) {
                return Err(crate::embedding::EmbeddingRouteError::new(
                    "gateway returned 503",
                ));
            }
            Ok(crate::embedding::EmbeddingRoute::current(
                self.client.clone(),
            ))
        }
    }

    let owner = OwnerId::new(uuid::Uuid::from_u128(99_102));
    let make_row = |id: u128, score: f32| crate::verbs::query::MemorySearchResult {
        series: uuid::Uuid::nil(),
        is_current: true,
        memory_id: MemoryId::new(uuid::Uuid::from_u128(id)),
        owner_id: owner,
        writer: crate::WriterAttribution {
            by: owner.into_inner(),
            via: None,
        },
        kind: crate::verbs::query::EntityKind::Fact,
        schema_id: crate::SchemaId::new("core/agent-note-v1".into()),
        created_at: time::OffsetDateTime::UNIX_EPOCH,
        occurred_at: None,
        snippet: format!("row {id}"),
        score,
        lexical_score: score,
        similarity_score: score,
    };
    let read = Arc::new(crate::engine::storage_port_tests::ReadOnlyFake {
        search_rows: vec![make_row(1, 0.9), make_row(2, 0.8)],
        ..Default::default()
    });
    let authz = crate::AuthzContext::for_subject(owner.as_user(), crate::AuthPath::HostBearer);

    let embed_calls = Arc::new(AtomicUsize::new(0));
    let client = BoundEmbeddingClient::bind(Arc::new(CountingEmbedding(Arc::clone(&embed_calls))))
        .expect("384");
    let router = Arc::new(FlakyRouter {
        client,
        fail: AtomicBool::new(false),
    });
    let engine = Arc::new(
        crate::Engine::new_or_panic_for_tests(
            crate::SpiiceRegistry::new().try_freeze().expect("freeze"),
            crate::StoragePorts::rejecting_with_memory_read(read),
        )
        .with_embedding_router(router.clone()),
    );

    let make_ctx = || {
        crate::test_fixtures::tool_ctx_on(
            owner,
            authz.clone(),
            Arc::clone(&engine),
            SpiiceServices::default(),
            ToolCaller::new("test", "test", "0"),
        )
    };

    let mut page1_args = args(SearchMemoriesMode::Hybrid);
    page1_args.limit = 1;
    let page1 = <super::SearchMemoriesTool as Tool>::call(make_ctx(), page1_args)
        .await
        .expect("page 1 succeeds");
    assert_eq!(page1.memories.len(), 1);
    assert_eq!(embed_calls.load(Ordering::SeqCst), 1);
    let cursor = page1.next_cursor.expect("page 1 minted a routed cursor");

    // Transient gateway 503 during continuation must return retryable
    // `Unavailable`, NOT `InvalidInput` ("cursor does not match").
    router.fail.store(true, Ordering::SeqCst);
    let mut page2_outage_args = args(SearchMemoriesMode::Hybrid);
    page2_outage_args.limit = 1;
    page2_outage_args.cursor = Some(cursor.clone());
    let outage_err = <super::SearchMemoriesTool as Tool>::call(make_ctx(), page2_outage_args)
        .await
        .expect_err("transient route error during continuation must fail retryably");
    assert!(
        matches!(outage_err, ToolError::Unavailable(_)),
        "expected retryable ToolError::Unavailable during gateway outage, got {outage_err:?}"
    );

    // Once the gateway recovers, retrying with the exact same cursor resumes
    // page 2 cleanly using the cached continuation plan (no re-embedding).
    router.fail.store(false, Ordering::SeqCst);
    let mut page2_retry_args = args(SearchMemoriesMode::Hybrid);
    page2_retry_args.limit = 1;
    page2_retry_args.cursor = Some(cursor);
    let page2 = <super::SearchMemoriesTool as Tool>::call(make_ctx(), page2_retry_args)
        .await
        .expect("page 2 resumes cleanly after gateway recovery");
    assert_eq!(page2.memories.len(), 1);
    assert_eq!(
        embed_calls.load(Ordering::SeqCst),
        1,
        "resumed continuation must reuse page 1's cached query vector"
    );
}

/// A two-owner hybrid search where Owner B's route lookup fails on page one:
/// B's lane degrades to lexical and page one mints a routed cursor. The cursor
/// keeps B lexical for the whole search: it continues while B's gateway still
/// fails and after B's route recovers, without routing B or embedding again.
/// Owner A's vector lane still binds the cursor: A's route moving rejects it,
/// and A's gateway failing is retryable.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn a_degraded_hybrid_lane_keeps_its_cursor_through_its_owners_outage_and_recovery() {
    #[derive(Debug)]
    struct CountingEmbedding {
        model: &'static str,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl crate::embedding::EmbeddingClient for CountingEmbedding {
        async fn embed(&self, _text: &str) -> Result<Vec<f32>, crate::embedding::LlmError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(vec![0.5; 384])
        }
        fn model_id(&self) -> &'static str {
            self.model
        }
        fn dim(&self) -> usize {
            384
        }
    }

    let bound = |model: &'static str, calls: &Arc<AtomicUsize>| {
        crate::embedding::BoundEmbeddingClient::bind(Arc::new(CountingEmbedding {
            model,
            calls: calls.clone(),
        }))
        .expect("384")
    };
    let owner_a = lane(1, None).space.owner;
    let owner_b = lane(2, None).space.owner;
    let row = |owner: OwnerId, id: u128| crate::verbs::query::MemorySearchResult {
        series: uuid::Uuid::nil(),
        is_current: true,
        memory_id: MemoryId::new(uuid::Uuid::from_u128(id)),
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
        score: 0.5,
        lexical_score: 0.5,
        similarity_score: 0.5,
    };
    let read = Arc::new(crate::engine::storage_port_tests::ReadOnlyFake {
        search_rows: (0..6)
            .flat_map(|n| [row(owner_a, 100 + n), row(owner_b, 200 + n)])
            .collect(),
        ..Default::default()
    });
    let (calls_a, calls_b) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let router = Arc::new(crate::test_fixtures::TestEmbeddingRouter::default());
    router.set_owner(owner_a, Some(bound("model-a", &calls_a)));
    router.refuse(owner_b, "route gateway answered 503");
    let engine = Arc::new(
        crate::Engine::new_or_panic_for_tests(
            crate::SpiiceRegistry::new().freeze_or_panic_for_tests(),
            crate::StoragePorts::rejecting_with_memory_read(read.clone()),
        )
        .with_embedding_router(router.clone()),
    );
    let authz = crate::AuthzContext::for_subject_with_role(
        owner_a.as_user(),
        [(owner_b, crate::access::Role::admin())],
        crate::AuthPath::HostBearer,
    );
    let page = |cursor: Option<String>| {
        let mut req = args(SearchMemoriesMode::Hybrid);
        req.spaces = vec!["current".into(), owner_b.into_inner().to_string()];
        req.limit = 1;
        req.cursor = cursor;
        <super::SearchMemoriesTool as Tool>::call(
            crate::test_fixtures::tool_ctx_on(
                owner_a,
                authz.clone(),
                engine.clone(),
                SpiiceServices::default(),
                ToolCaller::new("test", "test", "0"),
            ),
            req,
        )
    };

    let page1 = page(None).await.expect("page 1 degrades B");
    assert!(page1.degraded_to_lexical);
    assert_eq!(page1.ranking, super::SearchRanking::Rank);
    let cursor1 = page1.next_cursor.expect("page 1 mints a routed cursor");
    assert!(matches!(
        super::SEARCH_CURSOR.peek::<PageCursor>(&cursor1),
        Some(PageCursor::Routed(_))
    ));

    let page2 = page(Some(cursor1))
        .await
        .expect("page 2 continues while B's gateway still fails");
    let cursor2 = page2.next_cursor.expect("page 2 next_cursor");

    router.set_owner(owner_b, Some(bound("model-b", &calls_b)));
    let page3 = page(Some(cursor2.clone()))
        .await
        .expect("page 3 continues after B's route recovers");
    assert!(
        page3.degraded_to_lexical,
        "B stays lexical for the whole search"
    );
    assert_eq!(calls_a.load(Ordering::SeqCst), 1, "A's query embeds once");
    assert_eq!(calls_b.load(Ordering::SeqCst), 0, "B is never embedded");
    {
        let recorded = read.searched_vectors.lock().expect("searched lock");
        assert_eq!(recorded.len(), 6, "two statements on each of three pages");
        let page_one_a = recorded[0].1.clone();
        for (owners, vector) in recorded.iter() {
            if owners == &vec![owner_b] {
                assert_eq!(vector, &None, "B's lane reads no vector");
            } else {
                assert_eq!(owners, &vec![owner_a]);
                assert_eq!(vector, &page_one_a, "A reads page one's vector");
            }
        }
    }

    router.set_owner(owner_a, Some(bound("model-a-moved", &calls_a)));
    let moved = page(Some(cursor2.clone()))
        .await
        .expect_err("A's route moving rejects the cursor");
    assert!(
        matches!(moved, ToolError::InvalidInput(ref msg) if msg.contains("does not match this query")),
        "{moved:?}"
    );

    router.refuse(owner_a, "route gateway answered 503");
    let outage = page(Some(cursor2.clone()))
        .await
        .expect_err("A's gateway failing is retryable");
    assert!(matches!(outage, ToolError::Unavailable(_)), "{outage:?}");

    router.set_owner(owner_a, Some(bound("model-a", &calls_a)));
    page(Some(cursor2))
        .await
        .expect("the plan outlives a rejected and a failed continuation");
    assert_eq!(calls_a.load(Ordering::SeqCst), 1);
}

/// Two Owners in distinct vector spaces search hybrid by relevance, and
/// storage refuses both vector statements as stale: page one reads both
/// Owners as one lexical statement, ranked by score with a stateless cursor,
/// and page two resumes that statement.
/// `Proxiima.Search.statementKeys`.
#[tokio::test]
async fn a_fully_refused_hybrid_search_pages_as_one_lexical_statement() {
    use crate::embedding::BoundEmbeddingClient;
    use crate::verbs::query::{EntityKind, MemorySearchResult};

    #[derive(Debug)]
    struct ModelEmbedding(&'static str);

    #[async_trait::async_trait]
    impl crate::embedding::EmbeddingClient for ModelEmbedding {
        async fn embed(&self, _text: &str) -> Result<Vec<f32>, crate::embedding::LlmError> {
            Ok(vec![0.5; 384])
        }
        fn model_id(&self) -> &'static str {
            self.0
        }
        fn dim(&self) -> usize {
            384
        }
    }

    let first = lane(1, None).space.owner;
    let second = OwnerId::from(crate::GroupId::new(uuid::Uuid::from_u128(2)));
    let row = |owner: OwnerId, id: u128, score: f32| MemorySearchResult {
        series: uuid::Uuid::nil(),
        is_current: true,
        memory_id: MemoryId::new(uuid::Uuid::from_u128(id)),
        owner_id: owner,
        writer: crate::WriterAttribution {
            by: uuid::Uuid::from_u128(1),
            via: None,
        },
        kind: EntityKind::Fact,
        schema_id: crate::SchemaId::new("core/agent-note-v1".into()),
        created_at: time::OffsetDateTime::UNIX_EPOCH,
        occurred_at: None,
        snippet: "needle".into(),
        score,
        lexical_score: score,
        similarity_score: 0.0,
    };
    let read = Arc::new(crate::engine::storage_port_tests::ReadOnlyFake {
        search_rows: vec![row(first, 10, 0.9), row(second, 20, 0.5)],
        refuse_vectors: true,
        ..Default::default()
    });
    let router = crate::test_fixtures::TestEmbeddingRouter::default();
    for (owner, model) in [(first, "model-a"), (second, "model-b")] {
        router.set_owner(
            owner,
            Some(BoundEmbeddingClient::bind(Arc::new(ModelEmbedding(model))).expect("384")),
        );
    }
    let engine = search_engine(
        crate::SpiiceRegistry::new(),
        crate::StoragePorts::rejecting_with_memory_read(read.clone()),
        router,
    );
    let ctx = crate::test_fixtures::tool_ctx_on(
        first,
        crate::AuthzContext::for_subject_with_role(
            first.as_user(),
            [(second, crate::access::Role::admin())],
            crate::AuthPath::HostBearer,
        ),
        engine,
        SpiiceServices::default(),
        ToolCaller::new("test", "test", "0"),
    );
    let page = |cursor: Option<String>| {
        let ctx = ctx.clone();
        let mut search = args(SearchMemoriesMode::Hybrid);
        search.limit = 1;
        search.spaces = vec!["current".into(), second.into_inner().to_string()];
        search.cursor = cursor;
        <super::SearchMemoriesTool as Tool>::call(ctx, search)
    };

    let first_page = page(None).await.expect("page one reads lexically");
    assert!(first_page.degraded_to_lexical);
    assert_eq!(first_page.ranking, super::SearchRanking::Score);
    assert!(first_page.has_more);
    let cursor = first_page.next_cursor.expect("a next cursor");
    assert!(
        !matches!(
            super::SEARCH_CURSOR.peek::<PageCursor>(&cursor),
            Some(PageCursor::Routed(_))
        ),
        "a lexical page mints a stateless cursor"
    );

    let second_page = page(Some(cursor))
        .await
        .expect("page two resumes the lexical statement");
    assert!(second_page.degraded_to_lexical);
    assert_eq!(second_page.ranking, super::SearchRanking::Score);
    assert_eq!(
        *read.searched.lock().expect("searched"),
        [
            vec![first],
            vec![second],
            vec![first, second],
            vec![first, second]
        ]
    );
}

/// A search and its payload read are two reads of the store.
#[tokio::test]
async fn a_memory_forgotten_before_its_payload_is_read_leaves_the_page() {
    let owner = crate::OwnerId::from(crate::UserId::new(uuid::Uuid::now_v7()));
    let row = |id: u128| crate::verbs::query::MemorySearchResult {
        series: uuid::Uuid::from_u128(id),
        is_current: true,
        memory_id: MemoryId::new(uuid::Uuid::from_u128(id)),
        owner_id: owner,
        writer: crate::WriterAttribution {
            by: owner.into_inner(),
            via: None,
        },
        kind: crate::verbs::query::EntityKind::Fact,
        schema_id: crate::SchemaId::new("core/agent-note-v1".into()),
        created_at: time::OffsetDateTime::UNIX_EPOCH,
        occurred_at: None,
        snippet: format!("row {id}"),
        score: 0.5,
        lexical_score: 0.5,
        similarity_score: 0.0,
    };
    let read = Arc::new(crate::engine::storage_port_tests::ReadOnlyFake {
        search_rows: vec![row(1), row(2)],
        forgotten: vec![MemoryId::new(uuid::Uuid::from_u128(1))],
        ..Default::default()
    });
    let engine = Arc::new(crate::Engine::new_or_panic_for_tests(
        crate::SpiiceRegistry::new().freeze_or_panic_for_tests(),
        crate::StoragePorts::rejecting_with_memory_read(read),
    ));
    let ctx = crate::test_fixtures::tool_ctx_on(
        owner,
        crate::AuthzContext::for_subject(owner.as_user(), crate::AuthPath::HostBearer),
        engine,
        SpiiceServices::default(),
        ToolCaller::new("test", "test", "0"),
    );
    let page = <super::SearchMemoriesTool as Tool>::call(ctx, args(SearchMemoriesMode::Lexical))
        .await
        .expect("a forgotten hit is no error");
    let read: Vec<uuid::Uuid> = page.memories.iter().map(|hit| hit.memory).collect();
    assert_eq!(read, [uuid::Uuid::from_u128(2)]);
}
