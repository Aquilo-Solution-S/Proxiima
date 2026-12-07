//! Parity between the bounded reverse overlap scan and forward head-window
//! fallback for `proxiima://memories/retracted-grounds` over Postgres, plus
//! forced-RLS `EXPLAIN (FORMAT JSON, ANALYZE)` plan-shape guards.

use std::sync::Arc;

use proxiima_core::read_models::{
    DerivedMemoryKind, GroundingSchemaSpec, MemorySchemaSpec, RetractedGroundsLimit,
    RetractedGroundsPage, RetractedGroundsRequest, grounding_schema_specs,
};
use proxiima_core::storage_ports::{
    FactIngestPort, MemoryAuthoringPort, MemoryReadPort, OwnerWritePermit,
};
use proxiima_core::verbs::fact_ingest::{AuthorizedFactWrite, FactIngestOutcome, FactWriteCommand};
use proxiima_core::verbs::schema::PayloadKind;
use proxiima_core::{
    AbstractionPayload, AgentDerivationV1, AuthPath, AuthzContext, EdgeEndpoint, EntityKind,
    GroupId, InterpretationConfidence, InterpretationV1, MemoryId, MemoryKind, OwnerId,
    PerspectivePayload, Role, SchemaId, SchemaVersion, SidecarPayload, SpiiceRegistry,
    SpiiceRegistryFrozen, SqlText, UserId, WriteSpaces,
};
use proxiima_storage_pg::test_fixtures::{TestMemory, create_group, create_user, fresh_pg};
use proxiima_storage_pg::verbs::query::{
    explain_retracted_grounds_forgotten_probe_for_tests,
    retracted_grounds_forward_window_sql_for_tests, retracted_grounds_reverse_window_sql_for_tests,
};
use proxiima_storage_pg::{PgStorage, begin_owner_transaction};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn payload_entity_kind(kind: PayloadKind) -> Option<EntityKind> {
    match kind {
        PayloadKind::Fact => Some(EntityKind::Fact),
        PayloadKind::Abstraction => Some(EntityKind::Abstraction),
        PayloadKind::Perspective => Some(EntityKind::Perspective),
        PayloadKind::Goal | PayloadKind::CitedObject => None,
    }
}

fn memory_schemas(registry: &SpiiceRegistryFrozen) -> Vec<MemorySchemaSpec> {
    registry
        .list()
        .into_iter()
        .filter_map(|schema| {
            let kind = payload_entity_kind(schema.kind)?;
            Some(MemorySchemaSpec::new(
                kind,
                SchemaId::new(schema.schema_id.as_str().to_string()),
                SchemaVersion::new(schema.schema_version.into_inner()),
                schema.sidecar_table,
            ))
        })
        .collect()
}

async fn write_derived(
    pg: &PgStorage,
    owner: OwnerId,
    kind: MemoryKind,
    handle: Option<Uuid>,
    title: &str,
    origins: Vec<(MemoryKind, MemoryId)>,
) -> TestResult<FactIngestOutcome> {
    let derivation = AgentDerivationV1 {
        title: title.to_owned(),
        body: format!("{title} body"),
        tags: Vec::new(),
        idempotency_key: None,
        source_memory_ids: origins.iter().map(|(_, id)| id.into_inner()).collect(),
        model_id: "test".to_owned(),
        client_name: "test".to_owned(),
        client_version: "1".to_owned(),
    };
    let command = FactWriteCommand {
        schema_id: <AgentDerivationV1 as AbstractionPayload>::schema_id(),
        schema_version: SchemaVersion::new(1),
        handle,
        source_id: None,
        ingest_key: None,
        payload: Vec::new(),
        rendered_text: None,
        lexical_language: Some(
            proxiima_core::lexical_language::LEXICAL_LANGUAGE_DEPLOYMENT_DEFAULT.to_owned(),
        ),
        receipt: None,
        occurred_at: None,
        citation: None,
        additional_references: origins
            .into_iter()
            .map(|(k, id)| EdgeEndpoint::memory(k, id))
            .collect(),
        refs: Vec::new(),
        blob_id: None,
        kind,
        request: None,
    };
    let payload = match kind {
        MemoryKind::Perspective => SidecarPayload::perspective(derivation),
        _ => SidecarPayload::abstraction(derivation),
    };
    let authorized = AuthorizedFactWrite::new_for_tests(
        OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact),
        command,
        None,
        Vec::new(),
    )
    .with_sidecar_payloads_for_tests(vec![payload]);
    Ok(pg
        .ingest_authorized_fact(&authorized, &WriteSpaces::declined())
        .await?)
}

async fn write_interpretation(
    pg: &PgStorage,
    owner: OwnerId,
    claim: &str,
    subjects: Vec<(MemoryId, MemoryKind)>,
    extra_refs: Vec<Uuid>,
) -> TestResult<FactIngestOutcome> {
    let mut all_refs: Vec<Uuid> = subjects.iter().map(|(id, _)| id.into_inner()).collect();
    all_refs.extend(extra_refs);
    let interpretation = InterpretationV1 {
        claim: claim.to_owned(),
        confidence: InterpretationConfidence::try_from(80)?,
        subjects,
        model_id: "test".to_owned(),
        client_name: "test".to_owned(),
        client_version: "1".to_owned(),
    };
    let command = FactWriteCommand {
        schema_id: <InterpretationV1 as PerspectivePayload>::schema_id(),
        schema_version: SchemaVersion::new(1),
        handle: None,
        source_id: None,
        ingest_key: None,
        payload: Vec::new(),
        rendered_text: None,
        lexical_language: Some(
            proxiima_core::lexical_language::LEXICAL_LANGUAGE_DEPLOYMENT_DEFAULT.to_owned(),
        ),
        receipt: None,
        occurred_at: None,
        citation: None,
        additional_references: Vec::new(),
        refs: all_refs,
        blob_id: None,
        kind: MemoryKind::Perspective,
        request: None,
    };
    let authorized = AuthorizedFactWrite::new_for_tests(
        OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact),
        command,
        None,
        Vec::new(),
    )
    .with_sidecar_payloads_for_tests(vec![SidecarPayload::perspective(interpretation)]);
    Ok(pg
        .ingest_authorized_fact(&authorized, &WriteSpaces::declined())
        .await?)
}

#[allow(clippy::too_many_arguments)]
async fn page_all(
    pg: &PgStorage,
    authz: &AuthzContext,
    read_owners: &[OwnerId],
    target_owner: Option<OwnerId>,
    kind: Option<DerivedMemoryKind>,
    limit: RetractedGroundsLimit,
    grounding: &[GroundingSchemaSpec],
    schemas: &[MemorySchemaSpec],
    reverse_cap: usize,
    window_cap: Option<usize>,
) -> TestResult<Vec<RetractedGroundsPage>> {
    let mut pages = Vec::new();
    let mut after = None;
    for _ in 0..16 {
        let page = pg
            .list_retracted_grounds_with_bounds_for_tests(
                authz.owner_scope(),
                read_owners,
                &RetractedGroundsRequest {
                    target_owner,
                    kind,
                    limit,
                    after,
                },
                grounding,
                schemas,
                reverse_cap,
                window_cap,
            )
            .await?;
        let next = page.next_cursor;
        pages.push(page);
        if next.is_none() {
            break;
        }
        after = next;
    }
    Ok(pages)
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "seeds every ground provenance, forgotten-head window, and retraction shape once to compare scan modes and window bounds"
)]
async fn reverse_overlap_and_forward_window_scans_return_identical_pages() -> TestResult {
    let (pg, _db) = fresh_pg("retracted_grounds_parity").await;
    let registry = Arc::new(SpiiceRegistry::new().freeze_or_panic_for_tests());
    let grounding = grounding_schema_specs(&registry);
    let schemas = memory_schemas(&registry);

    let user_a = UserId::new(Uuid::now_v7());
    let user_b = UserId::new(Uuid::now_v7());
    let group_id = GroupId::new(Uuid::now_v7());
    create_user(pg.pool_for_tests(), user_a).await?;
    create_user(pg.pool_for_tests(), user_b).await?;
    create_group(pg.pool_for_tests(), group_id).await?;
    let owner_a = OwnerId::from(user_a);
    let owner_b = OwnerId::from(user_b);
    let group = OwnerId::from(group_id);

    let f_live = TestMemory::fact().create(&pg, owner_a).await?;
    let f_forgotten_a = TestMemory::fact().create(&pg, owner_a).await?;
    let f_forgotten_group = TestMemory::fact().create(&pg, group).await?;
    let f_forgotten_b = TestMemory::fact().create(&pg, owner_b).await?;
    let f_episode_bind = TestMemory::fact().create(&pg, owner_a).await?;
    let f_erased = TestMemory::fact().create(&pg, owner_a).await?;
    let f_erased_id = f_erased.memory_id;

    // 1. Clean Abstraction over live Fact -> excluded.
    let _a_clean = write_derived(
        &pg,
        owner_a,
        MemoryKind::Abstraction,
        None,
        "clean abs",
        vec![(MemoryKind::Fact, f_live.memory_id)],
    )
    .await?;

    // 2. Superseded stale Abstraction -> excluded.
    let a_superseded_v1 = write_derived(
        &pg,
        owner_a,
        MemoryKind::Abstraction,
        None,
        "superseded v1",
        vec![(MemoryKind::Fact, f_forgotten_a.memory_id)],
    )
    .await?;
    let _a_superseded_v2 = write_derived(
        &pg,
        owner_a,
        MemoryKind::Abstraction,
        Some(a_superseded_v1.handle),
        "superseded v2",
        vec![(MemoryKind::Fact, f_live.memory_id)],
    )
    .await?;

    // 3. Stale Abstraction in owner_a over [f_live, f_forgotten_a, f_erased_id].
    let a_mixed = write_derived(
        &pg,
        owner_a,
        MemoryKind::Abstraction,
        None,
        "mixed abs",
        vec![
            (MemoryKind::Fact, f_live.memory_id),
            (MemoryKind::Fact, f_forgotten_a.memory_id),
            (MemoryKind::Fact, f_erased_id),
        ],
    )
    .await?;

    // 4. All-forgotten derived head between live stale heads so window_cap=1
    //    exercises an empty live window and still advances past it cleanly.
    let a_forgotten_head = write_derived(
        &pg,
        owner_a,
        MemoryKind::Abstraction,
        None,
        "forgotten head abs",
        vec![(MemoryKind::Fact, f_live.memory_id)],
    )
    .await?;

    // 5. Stale Abstraction in group over [f_forgotten_a, f_forgotten_b].
    let a_group = write_derived(
        &pg,
        group,
        MemoryKind::Abstraction,
        None,
        "group abs",
        vec![
            (MemoryKind::Fact, f_forgotten_a.memory_id),
            (MemoryKind::Fact, f_forgotten_b.memory_id),
        ],
    )
    .await?;

    // 6. Interpretation Perspective over [f_live] plus forgotten non-subject ref -> excluded.
    let p_non_subject_only = write_interpretation(
        &pg,
        owner_a,
        "non-subject ref only",
        vec![(f_live.memory_id, MemoryKind::Fact)],
        vec![f_episode_bind.memory_id.into_inner()],
    )
    .await?;

    // 7. Interpretation Perspective over [f_forgotten_group, f_live] -> included.
    let p_interp_stale = write_interpretation(
        &pg,
        owner_a,
        "stale interpretation",
        vec![
            (f_forgotten_group.memory_id, MemoryKind::Fact),
            (f_live.memory_id, MemoryKind::Fact),
        ],
        Vec::new(),
    )
    .await?;

    // 8. Derived Perspective over live a_mixed -> excluded (direct 1-hop only).
    let _p_derived_live = write_derived(
        &pg,
        owner_a,
        MemoryKind::Perspective,
        None,
        "derived persp",
        vec![(MemoryKind::Abstraction, a_mixed.memory_id)],
    )
    .await?;

    // Hard-erase f_erased (trigger writes erased_pin_target) and forget target rows.
    let mut tx = pg.pool_for_tests().begin().await?;
    sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM proxiima_core.memory WHERE t = $1")
        .bind(f_erased_id.into_inner())
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM proxiima_core.memory_head WHERE t = $1")
        .bind(f_erased_id.into_inner())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    for (owner, memory_id, kind) in [
        (owner_a, f_forgotten_a.memory_id, MemoryKind::Fact),
        (owner_a, f_episode_bind.memory_id, MemoryKind::Fact),
        (owner_a, a_forgotten_head.memory_id, MemoryKind::Abstraction),
        (group, f_forgotten_group.memory_id, MemoryKind::Fact),
        (owner_b, f_forgotten_b.memory_id, MemoryKind::Fact),
    ] {
        let permit = OwnerWritePermit::new_for_tests(owner, kind);
        pg.forget_memory(&permit, memory_id).await?;
    }

    let authz_a = proxiima_core::test_fixtures::authenticated_context(
        AuthzContext::for_subject_with_role(user_a, [(group, Role::admin())], AuthPath::HostBearer),
    );
    let read_owners_a = vec![owner_a, group];

    for target_owner in [None, Some(owner_a), Some(group)] {
        for kind in [
            None,
            Some(DerivedMemoryKind::Abstraction),
            Some(DerivedMemoryKind::Perspective),
        ] {
            for raw_limit in [1_u32, 2, 10] {
                let limit = RetractedGroundsLimit::clamped(raw_limit).expect("nonzero");
                let baseline = page_all(
                    &pg,
                    &authz_a,
                    &read_owners_a,
                    target_owner,
                    kind,
                    limit,
                    &grounding,
                    &schemas,
                    4096,
                    None,
                )
                .await?;
                for (reverse_cap, window_cap) in [
                    (4096, Some(1)),
                    (4096, Some(2)),
                    (0, None),
                    (0, Some(1)),
                    (0, Some(2)),
                ] {
                    let candidate = page_all(
                        &pg,
                        &authz_a,
                        &read_owners_a,
                        target_owner,
                        kind,
                        limit,
                        &grounding,
                        &schemas,
                        reverse_cap,
                        window_cap,
                    )
                    .await?;
                    assert_eq!(
                        baseline, candidate,
                        "mismatch (target={target_owner:?}, kind={kind:?}, limit={raw_limit}, reverse_cap={reverse_cap}, window_cap={window_cap:?})"
                    );
                }
            }
        }
    }

    let all = pg
        .list_retracted_grounds(
            authz_a.owner_scope(),
            &read_owners_a,
            &RetractedGroundsRequest {
                target_owner: None,
                kind: None,
                limit: RetractedGroundsLimit::DEFAULT,
                after: None,
            },
            &grounding,
            &schemas,
        )
        .await?;
    let ids: Vec<MemoryId> = all.memories.iter().map(|entry| entry.memory_id).collect();
    assert_eq!(
        ids,
        vec![
            p_interp_stale.memory_id,
            a_group.memory_id,
            a_mixed.memory_id
        ],
        "newest-first exact set excluding clean, superseded, forgotten-head, 2-hop, and non-subject-only rows: {all:#?}"
    );
    assert!(
        !ids.contains(&p_non_subject_only.memory_id),
        "non-subject ref must never trigger debt"
    );
    assert_eq!(all.memories[0].summary.grounds, 2);
    assert_eq!(
        all.memories[0].summary.forgotten,
        vec![f_forgotten_group.memory_id]
    );
    assert_eq!(all.memories[0].summary.erased, 0);

    assert_eq!(all.memories[1].summary.grounds, 2);
    assert_eq!(
        all.memories[1].summary.forgotten,
        vec![f_forgotten_a.memory_id]
    );
    assert_eq!(all.memories[1].summary.erased, 0);

    assert_eq!(all.memories[2].summary.grounds, 3);
    assert_eq!(
        all.memories[2].summary.forgotten,
        vec![f_forgotten_a.memory_id]
    );
    assert_eq!(all.memories[2].summary.erased, 1);

    assert_eq!(
        all.memories[0].schema_id,
        SchemaId::new("core/interpretation-v1".to_string())
    );
    Ok(())
}

fn collect_relation_scans(
    plan: &serde_json::Value,
    relation: &str,
    out: &mut Vec<(String, String)>,
) {
    match plan {
        serde_json::Value::Array(items) => {
            for item in items {
                collect_relation_scans(item, relation, out);
            }
        }
        serde_json::Value::Object(map) => {
            if map.get("Relation Name").and_then(serde_json::Value::as_str) == Some(relation) {
                let node_type = map
                    .get("Node Type")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("<unknown>")
                    .to_owned();
                if let Some(index) = map.get("Index Name").and_then(serde_json::Value::as_str) {
                    out.push((node_type, index.to_owned()));
                } else if node_type == "Bitmap Heap Scan" {
                    let mut child_indexes = Vec::new();
                    if let Some(plans) = map.get("Plans") {
                        collect_bitmap_index_names(plans, &mut child_indexes);
                    }
                    if child_indexes.is_empty() {
                        out.push((node_type, "<no index>".to_owned()));
                    } else {
                        for idx in child_indexes {
                            out.push((node_type.clone(), idx));
                        }
                    }
                } else {
                    out.push((node_type, "<no index>".to_owned()));
                }
            }
            for value in map.values() {
                collect_relation_scans(value, relation, out);
            }
        }
        _ => {}
    }
}

fn collect_bitmap_index_names(plan: &serde_json::Value, out: &mut Vec<String>) {
    match plan {
        serde_json::Value::Array(items) => {
            for item in items {
                collect_bitmap_index_names(item, out);
            }
        }
        serde_json::Value::Object(map) => {
            if map.get("Node Type").and_then(serde_json::Value::as_str) == Some("Bitmap Index Scan")
                && let Some(index) = map.get("Index Name").and_then(serde_json::Value::as_str)
            {
                out.push(index.to_owned());
            }
            if let Some(plans) = map.get("Plans") {
                collect_bitmap_index_names(plans, out);
            }
        }
        _ => {}
    }
}

fn max_memory_rows_removed_by_filter(plan: &serde_json::Value) -> f64 {
    match plan {
        serde_json::Value::Array(items) => items
            .iter()
            .map(max_memory_rows_removed_by_filter)
            .fold(0.0, f64::max),
        serde_json::Value::Object(map) => {
            let own =
                if map.get("Relation Name").and_then(serde_json::Value::as_str) == Some("memory") {
                    let removed = map
                        .get("Rows Removed by Filter")
                        .and_then(serde_json::Value::as_f64)
                        .unwrap_or(0.0);
                    let loops = map
                        .get("Actual Loops")
                        .and_then(serde_json::Value::as_f64)
                        .unwrap_or(1.0);
                    removed * loops
                } else {
                    0.0
                };
            map.values()
                .map(max_memory_rows_removed_by_filter)
                .fold(own, f64::max)
        }
        _ => 0.0,
    }
}

fn plan_total_cost(plan: &serde_json::Value) -> f64 {
    plan.as_array()
        .and_then(|rows| rows.first())
        .and_then(|root| root.get("Plan"))
        .and_then(|node| node.get("Total Cost"))
        .and_then(serde_json::Value::as_f64)
        .expect("EXPLAIN JSON carries root Plan.Total Cost")
}

/// Forced-RLS `EXPLAIN (FORMAT JSON, ANALYZE)` plan-shape guards:
/// - Forgotten probe uses `memory_forgotten_owner_t_idx`.
/// - Reverse and forward head windows (both owner-only and goal-routed) read
///   `memory_head_owner_abstraction_t_idx` and `memory_head_owner_perspective_t_idx`
///   with zero Fact-head scans and estimated cost well below `jit_above_cost` (100,000).
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "seeds decoy Facts and verifies all four forced-RLS query plans against one database"
)]
async fn retracted_grounds_plans_use_partial_indexes_under_forced_rls() -> TestResult {
    let (pg, _db) = fresh_pg("retracted_grounds_plans").await;
    let registry = Arc::new(SpiiceRegistry::new().freeze_or_panic_for_tests());
    let grounding = grounding_schema_specs(&registry);

    let user = UserId::new(Uuid::now_v7());
    create_user(pg.pool_for_tests(), user).await?;
    let owner = OwnerId::from(user);

    // Seed decoy Facts plus derived Abstractions and Perspectives.
    let mut facts = Vec::new();
    for _ in 0..250 {
        facts.push(TestMemory::fact().create(&pg, owner).await?.memory_id);
    }
    for (i, &fact) in facts.iter().enumerate().take(10) {
        write_derived(
            &pg,
            owner,
            MemoryKind::Abstraction,
            None,
            &format!("abs-{i}"),
            vec![(MemoryKind::Fact, fact)],
        )
        .await?;
        write_interpretation(
            &pg,
            owner,
            &format!("interp-{i}"),
            vec![(fact, MemoryKind::Fact)],
            Vec::new(),
        )
        .await?;
    }
    let permit = OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact);
    pg.forget_memory(&permit, facts[0]).await?;
    pg.forget_memory(&permit, facts[1]).await?;

    sqlx::query("ANALYZE proxiima_core.memory")
        .execute(pg.pool_for_tests())
        .await?;
    sqlx::query("ANALYZE proxiima_core.memory_head")
        .execute(pg.pool_for_tests())
        .await?;

    let authz = proxiima_core::test_fixtures::authenticated_context(AuthzContext::for_subject(
        user,
        AuthPath::HostBearer,
    ));
    let scope = authz.owner_scope().expect("authenticated owner scope");
    let runtime_pool = pg.clone_pool_for_backend();
    let owner_ids = vec![owner.into_inner()];
    let retracted_ids = vec![facts[0].into_inner(), facts[1].into_inner()];

    // 1. Forgotten probe under forced RLS + lifecycle scope.
    {
        let mut tx = begin_owner_transaction(&runtime_pool, scope).await?;
        let plan = explain_retracted_grounds_forgotten_probe_for_tests(&mut tx, &owner_ids).await?;
        tx.rollback().await?;
        assert!(
            plan.to_string().contains("memory_forgotten_owner_t_idx"),
            "forgotten probe must use memory_forgotten_owner_t_idx under forced RLS: {plan}"
        );
    }

    // 2. Reverse & forward windows (owner-only and goal-routed) under forced RLS.
    let mut tx = begin_owner_transaction(&runtime_pool, scope).await?;
    sqlx::query("SET LOCAL enable_seqscan = off")
        .execute(&mut *tx)
        .await?;

    for (label, has_goal_routes) in [("owner_reverse", false), ("goal_reverse", true)] {
        let mut explain = SqlText::new("EXPLAIN (FORMAT JSON, ANALYZE) ");
        explain.push_text(&retracted_grounds_reverse_window_sql_for_tests(
            &grounding,
            None,
            has_goal_routes,
        ));
        let plan: serde_json::Value = sqlx::query_scalar(explain)
            .bind(&owner_ids)
            .bind(None::<Uuid>)
            .bind(&retracted_ids)
            .bind(vec!["perspective"])
            .bind(vec!["core/interpretation-v1"])
            .fetch_one(&mut *tx)
            .await?;
        let mut head_scans = Vec::new();
        collect_relation_scans(&plan, "memory_head", &mut head_scans);
        let indexes: Vec<&str> = head_scans.iter().map(|(_, idx)| idx.as_str()).collect();
        assert!(
            indexes.contains(&"memory_head_owner_abstraction_t_idx")
                && indexes.contains(&"memory_head_owner_perspective_t_idx"),
            "{label} must read both derived partial indexes under forced RLS; scans={head_scans:?}, plan={plan}"
        );
        assert!(
            indexes.iter().all(|idx| {
                *idx == "memory_head_owner_abstraction_t_idx"
                    || *idx == "memory_head_owner_perspective_t_idx"
            }),
            "{label} must never scan Fact or full memory_head indexes; scans={head_scans:?}, plan={plan}"
        );
        let cost = plan_total_cost(&plan);
        assert!(
            cost < 50_000.0,
            "{label} estimated cost {cost} must stay well below jit_above_cost (100,000): {plan}"
        );
        let removed_memory = max_memory_rows_removed_by_filter(&plan);
        assert!(
            removed_memory <= 20.0,
            "{label} must inspect only derived heads on memory, not the 250 decoy Facts (removed={removed_memory}): {plan}"
        );
    }

    {
        let mut explain = SqlText::new("EXPLAIN (FORMAT JSON, ANALYZE) ");
        explain.push_text(&retracted_grounds_forward_window_sql_for_tests(
            &grounding, None, false,
        ));
        let plan: serde_json::Value = sqlx::query_scalar(explain)
            .bind(&owner_ids)
            .bind(None::<Uuid>)
            .fetch_one(&mut *tx)
            .await?;
        let mut head_scans = Vec::new();
        collect_relation_scans(&plan, "memory_head", &mut head_scans);
        let indexes: Vec<&str> = head_scans.iter().map(|(_, idx)| idx.as_str()).collect();
        assert!(
            indexes.contains(&"memory_head_owner_abstraction_t_idx")
                && indexes.contains(&"memory_head_owner_perspective_t_idx")
                && indexes.iter().all(|idx| {
                    *idx == "memory_head_owner_abstraction_t_idx"
                        || *idx == "memory_head_owner_perspective_t_idx"
                }),
            "forward window must read only derived partial indexes; scans={head_scans:?}, plan={plan}"
        );
        let cost = plan_total_cost(&plan);
        assert!(
            cost < 50_000.0,
            "forward window estimated cost {cost} must stay well below jit_above_cost (100,000): {plan}"
        );
    }
    tx.rollback().await?;
    Ok(())
}
