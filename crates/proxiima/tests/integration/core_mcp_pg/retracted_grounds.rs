//! `proxiima://memories/retracted-grounds` and the passive `retracted_grounds`
//! badge on `proxiima://memory/{id}` and `proxiima://memories`.

use proxiima::{CoreMcpErrorKind, Proxiima, ReadPin, ReadSet};
use proxiima_core::{AuthzContext, GroupId, MemoryId, OwnerId, Relation, Role, UserId};
use uuid::Uuid;

use super::erased_targets::{erase_group, register_abandoned_group};
use super::split_core_db::clone_split_core_db;
use super::{
    AgentMemoryApp, call_test_model_tool, read_test_model_resource, seed_group_membership,
    server_issued_group_space_selector, space_authz, storage,
};

fn handle(value: &serde_json::Value) -> String {
    value["handle"].as_str().expect("handle").to_owned()
}

fn memory_ids(page: &serde_json::Value) -> Vec<&str> {
    page["memories"]
        .as_array()
        .expect("memories array")
        .iter()
        .map(|item| item["memory"].as_str().expect("memory"))
        .collect()
}

fn reading(authz: &AuthzContext, reads: &[(&str, OwnerId)]) -> AuthzContext {
    let pins = reads.iter().map(|(memory, space)| ReadPin::Local {
        memory: MemoryId::new(Uuid::parse_str(memory).expect("memory uuid")),
        space: *space,
    });
    authz
        .clone()
        .with_read_set(ReadSet::new(pins).expect("one space per memory"))
        .expect("read set binds")
}

/// Covers origin-based Abstractions & Perspectives, `PayloadOnly`
/// interpretations, `core_episode_commit(bind: true)` write-act exclusion,
/// `kind` filtering, keyset pagination + cursor rebind refusal, passive read
/// badges on `proxiima://memory/{id}` and `proxiima://memories`, 1-hop cascade,
/// and clearing via restore + supersede.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "walks the full retraction, cascade, restore, and supersede lifecycle on one fixture"
)]
async fn retracted_grounds_tracks_origins_interpretations_cascade_and_supersede() {
    let split_db = clone_split_core_db("proxiima_retracted_grounds_lifecycle")
        .await
        .expect("PG required for tests");
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(runtime_url.clone())
                    .store_number(0)
                    .platform_database_url(platform_url.clone())
                    .owner(owner)
                    .served_surface(proxiima_core::ServedSurface::All)
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let authz = space_authz(owner, vec![owner], Role::admin());
        let call = |tool: &'static str, args: serde_json::Value| {
            call_test_model_tool(&tools, authz.clone(), owner, tool, args)
        };
        let read = |uri: String| {
            let tools = &tools;
            let authz = authz.clone();
            async move { read_test_model_resource(tools, authz, owner, &uri).await }
        };

        let f1 = handle(
            &call(
                "core_remember",
                serde_json::json!({"title": "kept fact", "body": "kept fact body", "tags": []}),
            )
            .await?,
        );
        let f2 = handle(
            &call(
                "core_remember",
                serde_json::json!({"title": "retract fact", "body": "retract fact body", "tags": []}),
            )
            .await?,
        );
        let f3 = handle(
            &call(
                "core_remember",
                serde_json::json!({"title": "other fact", "body": "other fact body", "tags": []}),
            )
            .await?,
        );
        let a_clean = handle(
            &call(
                "core_derive",
                serde_json::json!({
                    "kind": "Abstraction",
                    "title": "clean conclusion",
                    "body": "rests on kept fact only",
                    "source_handles": [f1],
                    "model_id": "test-model"
                }),
            )
            .await?,
        );
        let a_stale = handle(
            &call(
                "core_derive",
                serde_json::json!({
                    "kind": "Abstraction",
                    "title": "stale conclusion",
                    "body": "rests on kept and retract fact",
                    "source_handles": [f1, f2],
                    "model_id": "test-model"
                }),
            )
            .await?,
        );
        let p_derived = handle(
            &call(
                "core_derive",
                serde_json::json!({
                    "kind": "Perspective",
                    "title": "derived stance",
                    "body": "rests on stale conclusion",
                    "source_handles": [a_stale],
                    "model_id": "test-model"
                }),
            )
            .await?,
        );
        let p_interp = handle(
            &call(
                "core_interpret",
                serde_json::json!({
                    "claim": "retract fact relates to other fact",
                    "confidence": 80,
                    "subjects": [f2, f3],
                    "model_id": "test-model"
                }),
            )
            .await?,
        );

        // Episode commit with `bind`: adds write_act to memory.refs of bound derived items.
        let episode = call(
            "core_episode_commit",
            serde_json::json!({
                "bind": ["derive", "stance:0"],
                "remember": [{"title": "ep fact", "body": "ep fact body"}],
                "derive": {
                    "title": "ep abstraction",
                    "body": "ep abstraction body",
                    "source_handles": ["remember:0"],
                    "model_id": "test-model"
                },
                "stance": [{
                    "claim": "ep interpretation claim",
                    "confidence": 75,
                    "subjects": ["remember:0"],
                    "model_id": "test-model"
                }]
            }),
        )
        .await?;
        let write_act = episode["write_act"].as_str().expect("write_act").to_owned();
        let ep_abs = episode["derived"].as_str().expect("ep derived").to_owned();
        let ep_interp = episode["stances"][0]
            .as_str()
            .expect("ep stance")
            .to_owned();

        // Initially clean: empty list, no badge anywhere.
        let initial = read("proxiima://memories/retracted-grounds".into()).await?;
        assert_eq!(memory_ids(&initial), Vec::<&str>::new(), "{initial}");
        assert_eq!(initial["has_more"], false);
        assert!(initial["next_cursor"].is_null());
        let a_stale_read = read(format!("proxiima://memory/{a_stale}")).await?;
        assert!(
            a_stale_read.get("retracted_grounds").is_none(),
            "clean memory must omit retracted_grounds: {a_stale_read}"
        );

        // Forgetting the episode's write_act must NOT flag episode-bound Abstraction or Perspective.
        call("core_forget", serde_json::json!({"memory": write_act})).await?;
        let after_write_act = read("proxiima://memories/retracted-grounds".into()).await?;
        assert_eq!(
            memory_ids(&after_write_act),
            Vec::<&str>::new(),
            "write-act episode binds are not grounds: {after_write_act}"
        );
        for ep_id in [&ep_abs, &ep_interp] {
            let mem = read(format!("proxiima://memory/{ep_id}")).await?;
            assert!(
                mem.get("retracted_grounds").is_none(),
                "episode-bound {ep_id} must stay clean: {mem}"
            );
        }

        // Forget f2: surfaces p_interp and a_stale (newest first), excluding a_clean and 2-hop p_derived.
        call("core_forget", serde_json::json!({"memory": f2})).await?;
        let debt = read("proxiima://memories/retracted-grounds".into()).await?;
        assert_eq!(
            memory_ids(&debt),
            vec![p_interp.as_str(), a_stale.as_str()],
            "{debt}"
        );
        assert_eq!(debt["has_more"], false);
        assert_eq!(debt["memories"][0]["kind"], "Perspective");
        assert_eq!(debt["memories"][0]["schema_id"], "core/interpretation-v1");
        assert_eq!(debt["memories"][0]["grounds"], 2);
        assert_eq!(debt["memories"][0]["forgotten"], serde_json::json!([f2]));
        assert_eq!(debt["memories"][0]["erased"], 0);
        assert_eq!(debt["memories"][0]["space"], "current");

        assert_eq!(debt["memories"][1]["kind"], "Abstraction");
        assert_eq!(debt["memories"][1]["schema_id"], "core/agent-derivation-v1");
        assert_eq!(debt["memories"][1]["title"], "stale conclusion");
        assert_eq!(debt["memories"][1]["grounds"], 2);
        assert_eq!(debt["memories"][1]["forgotten"], serde_json::json!([f2]));
        assert_eq!(debt["memories"][1]["erased"], 0);

        // Kind filters.
        let abs_only =
            read("proxiima://memories/retracted-grounds?kind=Abstraction".into()).await?;
        assert_eq!(memory_ids(&abs_only), vec![a_stale.as_str()]);
        let persp_only =
            read("proxiima://memories/retracted-grounds?kind=Perspective".into()).await?;
        assert_eq!(memory_ids(&persp_only), vec![p_interp.as_str()]);

        // Keyset pagination and cursor rebind refusal.
        let page1 = read("proxiima://memories/retracted-grounds?limit=1".into()).await?;
        assert_eq!(memory_ids(&page1), vec![p_interp.as_str()]);
        assert_eq!(page1["has_more"], true);
        let cursor = page1["next_cursor"]
            .as_str()
            .expect("next_cursor")
            .to_owned();
        let page2 = read(format!(
            "proxiima://memories/retracted-grounds?limit=1&cursor={cursor}"
        ))
        .await?;
        assert_eq!(memory_ids(&page2), vec![a_stale.as_str()]);
        assert_eq!(page2["has_more"], false);
        assert!(page2["next_cursor"].is_null());

        let rebound = read(format!(
            "proxiima://memories/retracted-grounds?kind=Abstraction&cursor={cursor}"
        ))
        .await
        .expect_err("changing kind filter with previous cursor must fail");
        assert_eq!(rebound.kind(), CoreMcpErrorKind::InvalidInput, "{rebound}");

        // Passive read-time badge on single and batch reads.
        let read_stale = read(format!("proxiima://memory/{a_stale}")).await?;
        assert_eq!(
            read_stale["retracted_grounds"],
            serde_json::json!({"forgotten": 1, "erased": 0}),
            "{read_stale}"
        );
        let read_clean = read(format!("proxiima://memory/{a_clean}")).await?;
        assert!(read_clean.get("retracted_grounds").is_none());
        let read_fact = read(format!("proxiima://memory/{f1}")).await?;
        assert!(read_fact.get("retracted_grounds").is_none());

        let batch = read(format!(
            "proxiima://memories?ids={f1},{a_clean},{a_stale},{p_interp}"
        ))
        .await?;
        let batch_items = batch["memories"].as_array().expect("batch memories");
        assert_eq!(batch_items.len(), 4);
        assert!(batch_items[0].get("retracted_grounds").is_none());
        assert!(batch_items[1].get("retracted_grounds").is_none());
        assert_eq!(
            batch_items[2]["retracted_grounds"],
            serde_json::json!({"forgotten": 1, "erased": 0})
        );
        assert_eq!(
            batch_items[3]["retracted_grounds"],
            serde_json::json!({"forgotten": 1, "erased": 0})
        );

        // 1-hop cascade: forgetting stale a_stale hides a_stale and surfaces p_derived.
        call("core_forget", serde_json::json!({"memory": a_stale})).await?;
        let cascaded = read("proxiima://memories/retracted-grounds".into()).await?;
        assert_eq!(
            memory_ids(&cascaded),
            vec![p_interp.as_str(), p_derived.as_str()],
            "{cascaded}"
        );
        assert_eq!(
            cascaded["memories"][1]["forgotten"],
            serde_json::json!([a_stale])
        );
        let read_p_derived = read(format!("proxiima://memory/{p_derived}")).await?;
        assert_eq!(
            read_p_derived["retracted_grounds"],
            serde_json::json!({"forgotten": 1, "erased": 0})
        );

        // Restore a_stale and supersede it over f1 only -> clears a_stale debt completely.
        call("core_restore", serde_json::json!({"memory": a_stale})).await?;
        let new_head = handle(
            &call(
                "core_derive",
                serde_json::json!({
                    "kind": "Abstraction",
                    "title": "re-derived conclusion",
                    "body": "now rests on kept fact only",
                    "source_handles": [f1],
                    "supersedes": a_stale,
                    "idempotency_key": "re-derive-over-kept-fact",
                    "model_id": "test-model"
                }),
            )
            .await?,
        );
        let after_supersede = read("proxiima://memories/retracted-grounds".into()).await?;
        assert_eq!(
            memory_ids(&after_supersede),
            vec![p_interp.as_str()],
            "superseded stale head must disappear: {after_supersede}"
        );
        let read_new_head = read(format!("proxiima://memory/{new_head}")).await?;
        assert!(
            read_new_head.get("retracted_grounds").is_none(),
            "re-derived head over live grounds omits badge: {read_new_head}"
        );

        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("retracted grounds lifecycle");
}

/// Hard-erased grounds are counted without ever naming erased UUIDs, and combine
/// cleanly with forgotten local grounds on both the resource and the read badge.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "seeds mixed kept, forgotten, and erased grounds on one fixture"
)]
async fn retracted_grounds_counts_erased_without_naming_ids_and_mixes_with_forgotten() {
    let split_db = clone_split_core_db("proxiima_retracted_grounds_erased")
        .await
        .expect("PG required for tests");
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let personal = OwnerId::from(UserId::new(Uuid::now_v7()));
        let group_id = GroupId::new(Uuid::now_v7());
        let group = OwnerId::from(group_id);
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(runtime_url.clone())
                    .store_number(0)
                    .platform_database_url(platform_url.clone())
                    .owner(personal)
                    .served_surface(proxiima_core::ServedSurface::All)
            })
            .build()
            .await?;
        register_abandoned_group(&platform_url, group_id).await?;
        let tools = built.host().core_mcp_tools();
        let authz = super::stored(split_db.name(), space_authz(personal, vec![personal, group], Role::admin())).await?;
        let shared = server_issued_group_space_selector(&tools, authz.clone(), personal).await;
        let call = |tool: &'static str, args: serde_json::Value| {
            call_test_model_tool(&tools, authz.clone(), personal, tool, args)
        };
        let read = |uri: String| {
            let tools = &tools;
            let authz = authz.clone();
            async move { read_test_model_resource(tools, authz, personal, &uri).await }
        };

        let f_keep = handle(
            &call(
                "core_remember",
                serde_json::json!({"title": "kept", "body": "kept", "tags": []}),
            )
            .await?,
        );
        let f_forget = handle(
            &call(
                "core_remember",
                serde_json::json!({"title": "forgotten", "body": "forgotten", "tags": []}),
            )
            .await?,
        );
        let f_erased = handle(
            &call(
                "core_remember",
                serde_json::json!({"space": shared, "title": "group fact", "body": "group fact", "tags": []}),
            )
            .await?,
        );
        let a_mixed = handle(
            &call(
                "core_derive",
                serde_json::json!({
                    "kind": "Abstraction",
                    "title": "mixed ground conclusion",
                    "body": "rests on kept, forgotten, and erased",
                    "source_handles": [f_keep, f_forget, f_erased],
                    "model_id": "test-model"
                }),
            )
            .await?,
        );
        let p_erased = handle(
            &call(
                "core_interpret",
                serde_json::json!({
                    "claim": "claim about soon-erased fact",
                    "confidence": 90,
                    "subjects": [f_erased],
                    "model_id": "test-model"
                }),
            )
            .await?,
        );

        erase_group(built.host().engine(), split_db.name(), group_id, &authz).await?;
        call("core_forget", serde_json::json!({"memory": f_forget})).await?;

        let debt = read("proxiima://memories/retracted-grounds".into()).await?;
        assert!(
            !debt.to_string().contains(&f_erased),
            "erased UUID must never appear in retracted-grounds output: {debt}"
        );
        assert_eq!(
            memory_ids(&debt),
            vec![p_erased.as_str(), a_mixed.as_str()],
            "{debt}"
        );
        assert_eq!(debt["memories"][0]["grounds"], 1);
        assert_eq!(debt["memories"][0]["forgotten"], serde_json::json!([]));
        assert_eq!(debt["memories"][0]["erased"], 1);

        assert_eq!(debt["memories"][1]["grounds"], 3);
        assert_eq!(debt["memories"][1]["forgotten"], serde_json::json!([f_forget]));
        assert_eq!(debt["memories"][1]["erased"], 1);

        let read_mixed = read(format!("proxiima://memory/{a_mixed}")).await?;
        assert_eq!(
            read_mixed["retracted_grounds"],
            serde_json::json!({"forgotten": 1, "erased": 1})
        );
        let read_erased = read(format!("proxiima://memory/{p_erased}")).await?;
        assert_eq!(
            read_erased["retracted_grounds"],
            serde_json::json!({"forgotten": 0, "erased": 1})
        );

        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("retracted grounds erased");
}

/// Multi-space default covers all readable spaces; `?space=` filters the listed
/// derived heads while still inspecting cross-space origins across the caller's
/// full read set; unreadable forgotten origins never leak through the listing
/// or through the passive badge.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "verifies owner_a and owner_b views before and after shared forget on one fixture"
)]
async fn retracted_grounds_respects_space_filters_cross_space_origins_and_rls() {
    let split_db = clone_split_core_db("proxiima_retracted_grounds_rls")
        .await
        .expect("PG required for tests");
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner_a = OwnerId::from(UserId::new(Uuid::now_v7()));
        let owner_b = OwnerId::from(UserId::new(Uuid::now_v7()));
        let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(runtime_url.clone())
                    .store_number(0)
                    .platform_database_url(platform_url.clone())
                    .owner(owner_a)
                    .served_surface(proxiima_core::ServedSurface::All)
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        seed_group_membership(&storage(&split_db).await?, &group, Relation::Admin, &owner_a).await;
        let authz_a = space_authz(owner_a, vec![owner_a, group], Role::admin());
        let authz_b = space_authz(owner_b, vec![owner_b, group], Role::admin());
        let shared = server_issued_group_space_selector(&tools, authz_a.clone(), owner_a).await;

        let f_priv = handle(
            &call_test_model_tool(
                &tools,
                authz_a.clone(),
                owner_a,
                "core_remember",
                serde_json::json!({"title": "private fact", "body": "private fact", "tags": []}),
            )
            .await?,
        );
        let f_shared = handle(
            &call_test_model_tool(
                &tools,
                authz_a.clone(),
                owner_a,
                "core_remember",
                serde_json::json!({"space": shared, "title": "shared fact", "body": "shared fact", "tags": []}),
            )
            .await?,
        );
        let a_priv = handle(
            &call_test_model_tool(
                &tools,
                authz_a.clone(),
                owner_a,
                "core_derive",
                serde_json::json!({
                    "kind": "Abstraction",
                    "title": "private conclusion",
                    "body": "private conclusion",
                    "source_handles": [f_priv],
                    "model_id": "test-model"
                }),
            )
            .await?,
        );
        let a_shared = handle(
            &call_test_model_tool(
                &tools,
                authz_a.clone(),
                owner_a,
                "core_derive",
                serde_json::json!({
                    "space": shared,
                    "kind": "Abstraction",
                    "title": "shared conclusion",
                    "body": "shared conclusion over private and shared",
                    "source_handles": [f_priv, f_shared],
                    "model_id": "test-model"
                }),
            )
            .await?,
        );

        // Forget owner_a's private fact.
        call_test_model_tool(
            &tools,
            authz_a.clone(),
            owner_a,
            "core_forget",
            serde_json::json!({"memory": f_priv}),
        )
        .await?;

        // owner_a omitted space -> sees both shared and private heads.
        let a_all = read_test_model_resource(
            &tools,
            authz_a.clone(),
            owner_a,
            "proxiima://memories/retracted-grounds",
        )
        .await?;
        assert_eq!(
            memory_ids(&a_all),
            vec![a_shared.as_str(), a_priv.as_str()],
            "{a_all}"
        );
        assert_eq!(a_all["memories"][0]["space"], shared.as_str());
        assert_eq!(a_all["memories"][1]["space"], "current");

        // owner_a filtering to shared space still detects the forgotten private cross-space origin.
        let a_group_only = read_test_model_resource(
            &tools,
            authz_a.clone(),
            owner_a,
            &format!("proxiima://memories/retracted-grounds?space={shared}"),
        )
        .await?;
        assert_eq!(memory_ids(&a_group_only), vec![a_shared.as_str()]);
        assert_eq!(
            a_group_only["memories"][0]["forgotten"],
            serde_json::json!([f_priv])
        );

        let a_current_only = read_test_model_resource(
            &tools,
            authz_a.clone(),
            owner_a,
            "proxiima://memories/retracted-grounds?space=current",
        )
        .await?;
        assert_eq!(memory_ids(&a_current_only), vec![a_priv.as_str()]);

        // owner_b reads group but NOT owner_a's personal space: must see NO debt and NO badge.
        let b_before = read_test_model_resource(
            &tools,
            authz_b.clone(),
            owner_b,
            "proxiima://memories/retracted-grounds",
        )
        .await?;
        assert_eq!(
            memory_ids(&b_before),
            Vec::<&str>::new(),
            "owner_b must not learn owner_a's private origin was forgotten: {b_before}"
        );
        let b_read_before = read_test_model_resource(
            &tools,
            authz_b.clone(),
            owner_b,
            &format!("proxiima://memory/{a_shared}"),
        )
        .await?;
        assert!(
            b_read_before.get("retracted_grounds").is_none(),
            "badge must not leak unreadable forgotten origin: {b_read_before}"
        );

        // Now forget the shared fact too: owner_b sees ONLY f_shared; owner_a sees both.
        call_test_model_tool(
            &tools,
            authz_a.clone(),
            owner_a,
            "core_forget",
            serde_json::json!({"space": shared, "memory": f_shared}),
        )
        .await?;
        let b_after = read_test_model_resource(
            &tools,
            authz_b.clone(),
            owner_b,
            "proxiima://memories/retracted-grounds",
        )
        .await?;
        assert_eq!(memory_ids(&b_after), vec![a_shared.as_str()], "{b_after}");
        assert_eq!(b_after["memories"][0]["grounds"], 2);
        assert_eq!(
            b_after["memories"][0]["forgotten"],
            serde_json::json!([f_shared])
        );
        assert!(
            !b_after.to_string().contains(&f_priv),
            "private forgotten UUID must stay absent for owner_b: {b_after}"
        );
        let b_read_after = read_test_model_resource(
            &tools,
            authz_b.clone(),
            owner_b,
            &format!("proxiima://memory/{a_shared}"),
        )
        .await?;
        assert_eq!(
            b_read_after["retracted_grounds"],
            serde_json::json!({"forgotten": 1, "erased": 0})
        );
        let a_read_after = read_test_model_resource(
            &tools,
            authz_a.clone(),
            owner_a,
            &format!("proxiima://memory/{a_shared}"),
        )
        .await?;
        assert_eq!(
            a_read_after["retracted_grounds"],
            serde_json::json!({"forgotten": 2, "erased": 0})
        );

        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("retracted grounds rls");
}

/// Session `read` pins (`memory.reads`, `Causa.principle_7_a_read_pin_never_grounds`)
/// are observation context rather than grounds: forgetting a read-only Fact never
/// flags the Abstraction in `retracted-grounds` or on `proxiima://memory/{id}`.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "verifies read-edge persistence, forget, listing, and badge on one fixture"
)]
async fn session_read_pins_never_create_retraction_debt() {
    let split_db = clone_split_core_db("proxiima_retracted_grounds_reads")
        .await
        .expect("PG required for tests");
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(runtime_url.clone())
                    .store_number(0)
                    .platform_database_url(platform_url.clone())
                    .owner(owner)
                    .served_surface(proxiima_core::ServedSurface::All)
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let authz = space_authz(owner, vec![owner], Role::admin());

        let f_origin = handle(
            &call_test_model_tool(
                &tools,
                authz.clone(),
                owner,
                "core_remember",
                serde_json::json!({"title": "origin fact", "body": "origin fact", "tags": []}),
            )
            .await?,
        );
        let f_read_only = handle(
            &call_test_model_tool(
                &tools,
                authz.clone(),
                owner,
                "core_remember",
                serde_json::json!({"title": "read context", "body": "read context", "tags": []}),
            )
            .await?,
        );
        let authz_with_read = reading(&authz, &[(&f_read_only, owner)]);
        let a_derived = handle(
            &call_test_model_tool(
                &tools,
                authz_with_read,
                owner,
                "core_derive",
                serde_json::json!({
                    "kind": "Abstraction",
                    "title": "derived with session read",
                    "body": "derived with session read",
                    "source_handles": [f_origin],
                    "model_id": "test-model"
                }),
            )
            .await?,
        );

        // Sanity check: the `read` edge really was persisted.
        let with_all_edges = read_test_model_resource(
            &tools,
            authz.clone(),
            owner,
            &format!("proxiima://memory/{a_derived}?neighbor_edges=all"),
        )
        .await?;
        assert!(
            with_all_edges["neighbor_edges"]
                .as_array()
                .expect("neighbor_edges")
                .iter()
                .any(|edge| edge["kind"] == "read" && edge["target"] == f_read_only.as_str()),
            "expected persisted read edge: {with_all_edges}"
        );

        call_test_model_tool(
            &tools,
            authz.clone(),
            owner,
            "core_forget",
            serde_json::json!({"memory": f_read_only}),
        )
        .await?;

        let debt = read_test_model_resource(
            &tools,
            authz.clone(),
            owner,
            "proxiima://memories/retracted-grounds",
        )
        .await?;
        assert_eq!(
            memory_ids(&debt),
            Vec::<&str>::new(),
            "read pins must not create retraction debt: {debt}"
        );
        let read_mem = read_test_model_resource(
            &tools,
            authz.clone(),
            owner,
            &format!("proxiima://memory/{a_derived}"),
        )
        .await?;
        assert!(
            read_mem.get("retracted_grounds").is_none(),
            "read pins must not produce a badge: {read_mem}"
        );

        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("retracted grounds read pins");
}

/// Non-admin roles respect per-kind read ceilings: a read-only viewer sees
/// derived heads up to its ceiling, while Fact-only and Abstraction-only
/// readers never see heads or forgotten grounds above their ceiling.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "verifies viewer, abstraction-ceiling, and fact-ceiling roles against one shared fixture"
)]
async fn retracted_grounds_respects_non_admin_role_ceilings() {
    let split_db = clone_split_core_db("proxiima_retracted_grounds_roles")
        .await
        .expect("PG required for tests");
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let admin_user = UserId::new(Uuid::now_v7());
        let viewer_user = UserId::new(Uuid::now_v7());
        let admin_owner = OwnerId::from(admin_user);
        let viewer_owner = OwnerId::from(viewer_user);
        let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(runtime_url.clone())
                    .store_number(0)
                    .platform_database_url(platform_url.clone())
                    .owner(admin_owner)
                    .served_surface(proxiima_core::ServedSurface::All)
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        seed_group_membership(&storage(&split_db).await?, &group, Relation::Admin, &admin_owner).await;
        let admin_authz = space_authz(admin_owner, vec![admin_owner, group], Role::admin());
        let shared =
            server_issued_group_space_selector(&tools, admin_authz.clone(), admin_owner).await;

        let f_shared = handle(
            &call_test_model_tool(
                &tools,
                admin_authz.clone(),
                admin_owner,
                "core_remember",
                serde_json::json!({"space": shared, "title": "shared fact", "body": "shared fact", "tags": []}),
            )
            .await?,
        );
        let a_shared = handle(
            &call_test_model_tool(
                &tools,
                admin_authz.clone(),
                admin_owner,
                "core_derive",
                serde_json::json!({
                    "space": shared,
                    "kind": "Abstraction",
                    "title": "shared abstraction",
                    "body": "shared abstraction",
                    "source_handles": [f_shared],
                    "model_id": "test-model"
                }),
            )
            .await?,
        );
        let p_shared = handle(
            &call_test_model_tool(
                &tools,
                admin_authz.clone(),
                admin_owner,
                "core_interpret",
                serde_json::json!({
                    "space": shared,
                    "claim": "shared claim over fact",
                    "confidence": 85,
                    "subjects": [f_shared],
                    "model_id": "test-model"
                }),
            )
            .await?,
        );
        call_test_model_tool(
            &tools,
            admin_authz.clone(),
            admin_owner,
            "core_forget",
            serde_json::json!({"space": shared, "memory": f_shared}),
        )
        .await?;

        // 1. Read-only Role::viewer() reads both Abstraction and Perspective debt + badges.
        let viewer_authz = space_authz(viewer_owner, vec![viewer_owner, group], Role::viewer());
        let viewer_debt = read_test_model_resource(
            &tools,
            viewer_authz.clone(),
            viewer_owner,
            "proxiima://memories/retracted-grounds",
        )
        .await?;
        assert_eq!(
            memory_ids(&viewer_debt),
            vec![p_shared.as_str(), a_shared.as_str()],
            "viewer sees both stale shared heads: {viewer_debt}"
        );
        let viewer_badge = read_test_model_resource(
            &tools,
            viewer_authz,
            viewer_owner,
            &format!("proxiima://memory/{p_shared}"),
        )
        .await?;
        assert_eq!(
            viewer_badge["retracted_grounds"],
            serde_json::json!({"forgotten": 1, "erased": 0})
        );

        // 2. Abstraction-ceiling reader sees only the Abstraction, never the Perspective.
        let abs_role = Role::new(
            proxiima_core::AccessCeiling::Abstraction,
            proxiima_core::AccessCeiling::None,
        )?;
        let abs_authz = space_authz(viewer_owner, vec![viewer_owner, group], abs_role);
        let abs_debt = read_test_model_resource(
            &tools,
            abs_authz,
            viewer_owner,
            "proxiima://memories/retracted-grounds",
        )
        .await?;
        assert_eq!(
            memory_ids(&abs_debt),
            vec![a_shared.as_str()],
            "abstraction-ceiling reader must not see Perspective heads: {abs_debt}"
        );

        // 3. Fact-ceiling reader sees no derived heads at all.
        let fact_role = Role::new(
            proxiima_core::AccessCeiling::Fact,
            proxiima_core::AccessCeiling::None,
        )?;
        let fact_authz = space_authz(viewer_owner, vec![viewer_owner, group], fact_role);
        let fact_debt = read_test_model_resource(
            &tools,
            fact_authz,
            viewer_owner,
            "proxiima://memories/retracted-grounds",
        )
        .await?;
        assert_eq!(
            memory_ids(&fact_debt),
            Vec::<&str>::new(),
            "fact-ceiling reader must see empty retracted-grounds: {fact_debt}"
        );

        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("retracted grounds non-admin roles");
}

/// Goal-routed sessions (`has_goal_routes = true`) surface Goal-published live
/// derived memories whose direct grounds are forgotten — including an older
/// Goal-published live version whose series's newer `memory_head` was forgotten
/// (`Proxiima.GoalCollaboration.preferOwnerHead`).
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "sets up Goal audience grant, publication, supersession, forgotten head, and guest reads on one fixture"
)]
async fn retracted_grounds_surfaces_goal_published_heads_including_live_version_under_forgotten_head()
 {
    let split_db = clone_split_core_db("proxiima_retracted_grounds_goal_routes")
        .await
        .expect("PG required for tests");
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let host_user = UserId::new(Uuid::now_v7());
        let guest_user = UserId::new(Uuid::now_v7());
        let host_owner = OwnerId::from(host_user);
        let guest_owner = OwnerId::from(guest_user);
        let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(runtime_url.clone())
                    .store_number(0)
                    .platform_database_url(platform_url.clone())
                    .owner(host_owner)
                    .served_surface(proxiima_core::ServedSurface::All)
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        seed_group_membership(&storage(&split_db).await?, &group, Relation::Admin, &host_owner).await;
        let host_authz = space_authz(host_owner, vec![host_owner, group], Role::admin());
        let guest_authz = space_authz(guest_owner, vec![guest_owner, group], Role::viewer());
        let shared =
            server_issued_group_space_selector(&tools, host_authz.clone(), host_owner).await;

        let f_shared = handle(
            &call_test_model_tool(
                &tools,
                host_authz.clone(),
                host_owner,
                "core_remember",
                serde_json::json!({"space": shared, "title": "shared ground", "body": "shared ground", "tags": []}),
            )
            .await?,
        );
        let f_keep = handle(
            &call_test_model_tool(
                &tools,
                host_authz.clone(),
                host_owner,
                "core_remember",
                serde_json::json!({"title": "host keep", "body": "host keep", "tags": []}),
            )
            .await?,
        );
        // Host derives a_v1 in host personal space over shared ground f_shared,
        // publishes a_v1 to a Goal shared with guest, then supersedes a_v1 with
        // private a_v2 and forgets a_v2. Guest still sees live a_v1 via
        // `goal_visible_memory_heads()`.
        let a_v1 = handle(
            &call_test_model_tool(
                &tools,
                host_authz.clone(),
                host_owner,
                "core_derive",
                serde_json::json!({
                    "kind": "Abstraction",
                    "title": "published v1",
                    "body": "published v1 over shared ground",
                    "source_handles": [f_shared],
                    "model_id": "test-model"
                }),
            )
            .await?,
        );
        let p_goal = handle(
            &call_test_model_tool(
                &tools,
                host_authz.clone(),
                host_owner,
                "core_interpret",
                serde_json::json!({
                    "claim": "goal motivation",
                    "confidence": 80,
                    "subjects": [f_keep],
                    "model_id": "test-model"
                }),
            )
            .await?,
        );
        let goal = call_test_model_tool(
            &tools,
            host_authz.clone(),
            host_owner,
            "core_goal",
            serde_json::json!({
                "action": "set",
                "schema_id": "core/simple-text-v1",
                "title": "shared goal",
                "text": "shared goal",
                "body": {},
                "evidence": [f_keep],
                "motivated_by": [p_goal],
                "idempotency_key": "retracted-goal-1"
            }),
        )
        .await?;
        let goal_handle = goal["goal_handle"]
            .as_str()
            .expect("goal_handle")
            .to_owned();
        call_test_model_tool(
            &tools,
            host_authz.clone(),
            host_owner,
            "core_goal",
            serde_json::json!({
                "action": "grant_access",
                "goal_handle": goal_handle,
                "subject": guest_user.into_inner().to_string(),
                "read_ceiling": "Perspective",
                "write_ceiling": "None",
                "manage": false
            }),
        )
        .await?;
        call_test_model_tool(
            &tools,
            host_authz.clone(),
            host_owner,
            "core_goal",
            serde_json::json!({
                "action": "publish",
                "goal_handle": goal_handle,
                "memory_id": a_v1,
                "permitted_use": "Read"
            }),
        )
        .await?;

        // Supersede a_v1 with unpublished a_v2, then forget a_v2 so memory_head points to a forgotten row.
        let a_v2 = handle(
            &call_test_model_tool(
                &tools,
                host_authz.clone(),
                host_owner,
                "core_derive",
                serde_json::json!({
                    "kind": "Abstraction",
                    "title": "unpublished v2",
                    "body": "unpublished v2",
                    "source_handles": [f_keep],
                    "supersedes": a_v1,
                    "idempotency_key": "supersede-before-forget",
                    "model_id": "test-model"
                }),
            )
            .await?,
        );
        call_test_model_tool(
            &tools,
            host_authz.clone(),
            host_owner,
            "core_forget",
            serde_json::json!({"memory": a_v2}),
        )
        .await?;

        // Forget the shared ground f_shared.
        call_test_model_tool(
            &tools,
            host_authz.clone(),
            host_owner,
            "core_forget",
            serde_json::json!({"space": shared, "memory": f_shared}),
        )
        .await?;

        // Guest sees published a_v1 through goal_visible_memory_heads() AND its matching passive badge.
        let guest_debt = read_test_model_resource(
            &tools,
            guest_authz.clone(),
            guest_owner,
            "proxiima://memories/retracted-grounds",
        )
        .await?;
        assert_eq!(
            memory_ids(&guest_debt),
            vec![a_v1.as_str()],
            "goal-routed guest must see live published a_v1 under forgotten memory_head: {guest_debt}"
        );
        assert_eq!(
            guest_debt["memories"][0]["forgotten"],
            serde_json::json!([f_shared])
        );
        let guest_badge = read_test_model_resource(
            &tools,
            guest_authz,
            guest_owner,
            &format!("proxiima://memory/{a_v1}"),
        )
        .await?;
        assert_eq!(
            guest_badge["retracted_grounds"],
            serde_json::json!({"forgotten": 1, "erased": 0})
        );

        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("retracted grounds goal routes");
}
