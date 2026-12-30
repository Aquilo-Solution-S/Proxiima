//! The tool pages a group's whole window under the answer byte limit.
//! The engine still reads the requested number of rows and edges.

use super::goal_evidence_kinds::{Env, handle_of};
use super::{
    AgentMemoryApp, GroupId, OwnerId, PgStorage, Proxiima, Relation, Role, UserId, Uuid,
    call_test_model_tool, clone_split_core_db, seed_group_membership,
    server_issued_group_space_selector, space_authz,
};
use proxiima::MAX_SEARCH_PAGE_LIMIT;
use proxiima_core::engine::SearchReadRequest;
use proxiima_core::verbs::query::{MemorySearchRequest, MemorySearchScope};
use serde_json::{Value, json};
use std::collections::HashSet;

/// Facts under each Abstraction: every episode adds this many origin edges.
const SOURCES: usize = 4;
/// More rows and origin edges than one search answer can hold.
const EPISODES: usize = 60;
/// Rows a window passes over before its first page.
const SKIP: usize = 7;
/// A window's page: above the search page size, below the rows it lists.
const WINDOW_PAGE: usize = 200;

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one group fixture, its whole listing and one window over it"
)]
async fn a_group_listing_pages_past_the_search_page_size() {
    let split_db = clone_split_core_db("proxiima_large_listing")
        .await
        .expect("PG required for tests");
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let member = OwnerId::from(UserId::new(Uuid::now_v7()));
        let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(runtime_url.clone())
                    .store_number(0)
                    .platform_database_url(platform_url.clone())
                    .owner(member)
                    .served_surface(proxiima_core::ServedSurface::All)
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let scope = proxiima_storage_pg::PgPlatformScope::new(
            sqlx::PgPool::connect(&platform_url).await?,
            &["proxiima_core"],
        )
        .await?;
        let pg = PgStorage::connect_with_config(
            &runtime_url,
            proxiima_storage_pg::PgPoolConfig::from_env()?,
            proxiima_storage_pg::PgTuning::from_env()?,
            scope,
            0,
        )
        .await?;
        seed_group_membership(&pg, &group, Relation::Admin, &member).await;
        let authz = space_authz(member, vec![member, group], Role::admin());
        let group_key = server_issued_group_space_selector(&tools, authz.clone(), member).await;

        // A note in the member's own space stays out of the group's listing.
        call_test_model_tool(
            &tools,
            authz.clone(),
            member,
            "core_remember",
            serde_json::json!({"title": "Own note", "body": "own", "tags": []}),
        )
        .await?;
        let mut written = std::collections::HashSet::new();
        for episode in 0..EPISODES {
            let remember: Vec<_> = (0..SOURCES)
                .map(|source| {
                    serde_json::json!({
                        "title": format!("Fact {episode}.{source}"),
                        "body": "listed body",
                        "tags": [],
                    })
                })
                .collect();
            let committed = call_test_model_tool(
                &tools,
                authz.clone(),
                member,
                "core_episode_commit",
                serde_json::json!({
                    "space": group_key,
                    "remember": remember,
                    "derive": {
                        "title": format!("Abstraction {episode}"),
                        "body": "derived body",
                        "source_handles": (0..SOURCES)
                            .map(|source| format!("remember:{source}"))
                            .collect::<Vec<_>>(),
                        "model_id": "test-model",
                    },
                }),
            )
            .await?;
            for handle in committed["remembered"]
                .as_array()
                .expect("remembered handles")
                .iter()
                .chain([&committed["derived"]])
            {
                written.insert(handle.as_str().expect("handle").to_owned());
            }
        }
        let rows = EPISODES * (SOURCES + 1);
        assert!(rows > WINDOW_PAGE && WINDOW_PAGE > MAX_SEARCH_PAGE_LIMIT as usize);

        let mut args = json!({
            "order": "recency", "spaces": [group_key], "limit": rows,
            "neighbor_edges": "structural",
        });
        let mut listed = Vec::new();
        let mut edges = HashSet::new();
        loop {
            let page = call_test_model_tool(
                &tools,
                authz.clone(),
                member,
                "core_search_memories",
                args.clone(),
            )
            .await?;
            assert_page(&page);
            let page_ids = ids(&page);
            for hit in page["memories"].as_array().unwrap() {
                assert!(hit["body"].is_string(), "every listed row carries its body");
                assert_eq!(hit["space"], group_key);
            }
            for edge in page["neighbor_edges"].as_array().unwrap() {
                assert!(
                    page_ids
                        .iter()
                        .any(|id| edge["source"] == *id || edge["target"] == *id)
                );
                edges.insert(edge.to_string());
            }
            listed.extend(page_ids);
            assert!(listed.len() <= rows, "the cursor must advance");
            if page["has_more"] == false {
                break;
            }
            args["cursor"] = page["next_cursor"].clone();
        }
        assert_eq!(listed.len(), rows);
        assert_eq!(listed.iter().cloned().collect::<HashSet<_>>(), written);
        assert_eq!(
            edges.len(),
            EPISODES * SOURCES,
            "every origin edge is hydrated"
        );
        // The engine still admits this group's entire window in one read.
        let engine_page = built
            .host()
            .engine()
            .search(
                &authz,
                &SearchReadRequest {
                    search: MemorySearchRequest::listing(
                        MemorySearchScope::Owners(vec![group]),
                        u32::try_from(rows)?,
                    ),
                    include_body: false,
                    neighbor_edges: proxiima::NeighborEdges::Structural,
                },
            )
            .await?;
        assert_eq!(engine_page.memories.len(), rows);
        assert_eq!(
            engine_page
                .memories
                .iter()
                .map(|row| row.memory_id.into_inner().to_string())
                .collect::<Vec<_>>(),
            listed,
            "the tool resumes in the engine's exact order"
        );
        assert_eq!(engine_page.neighbor_edges.len(), EPISODES * SOURCES);

        let mut window_args = serde_json::json!({
            "spaces": [group_key], "limit": WINDOW_PAGE, "skip": SKIP, "include_body": false,
        });
        let mut windowed = Vec::new();
        let mut pages = Vec::new();
        loop {
            let page = call_test_model_tool(
                &tools,
                authz.clone(),
                member,
                "core_search_memories",
                window_args.clone(),
            )
            .await?;
            assert_page(&page);
            assert!(
                page["memories"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|hit| hit.get("body").is_none())
            );
            pages.push(ids(&page).len());
            windowed.extend(ids(&page));
            assert!(windowed.len() <= rows - SKIP);
            if page["has_more"] == false {
                break;
            }
            window_args["cursor"] = page["next_cursor"].clone();
        }
        assert!(
            pages.len() > 2,
            "the byte limit shortens the requested pages"
        );
        assert!(pages.iter().all(|size| *size <= WINDOW_PAGE));
        assert_eq!(
            windowed,
            listed[SKIP..],
            "the window is the listing from row {SKIP} on"
        );

        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("large listing test failed");
}

fn ids(page: &serde_json::Value) -> Vec<String> {
    page["memories"]
        .as_array()
        .expect("listing memories")
        .iter()
        .map(|hit| hit["memory"].as_str().expect("listed id").to_owned())
        .collect()
}

fn assert_page(page: &Value) {
    let bytes = serde_json::to_vec(page).unwrap().len();
    assert!(
        bytes <= 32 * 1024,
        "serialized search page had {bytes} bytes"
    );
    assert!(
        !ids(page).is_empty(),
        "a page of matching rows must advance"
    );
    assert_eq!(page["has_more"], page["next_cursor"].is_string());
    if page["has_more"] == true {
        assert!(page["omitted"].to_string().contains("next_cursor"));
    } else {
        assert!(page["next_cursor"].is_null());
    }
    for hit in page["memories"].as_array().unwrap() {
        let version = hit["memory"].as_str().unwrap();
        assert_eq!(hit["uri"], format!("proxiima://memory/{version}"));
        assert!(hit["kind"].is_string());
    }
}

fn assert_search_only_recovery(page: &Value) {
    let advice = page["omitted"].to_string();
    assert!(
        advice.contains("single-memory") && advice.contains("batch read access"),
        "{advice}"
    );
    assert_eq!(advice.matches("batch read access").count(), 1);
    assert!(advice.contains("memory UUID") && advice.contains("exact version"));
    assert!(!advice.contains("uri") && !advice.contains("body_max_chars"));
    assert!(page["memories"][0].get("uri").is_none() && !page.to_string().contains("proxiima://"));
}

#[tokio::test]
async fn oversized_bodies_advance_by_exact_version_in_either_order()
-> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new("proxiima_search_answer_bytes").await?;
    // Each control character costs six bytes when serialized. A short escaped
    // string and a four-byte character do not cost the same as a Rust char.
    let body = format!("needle {} end", "\u{1}\u{2}\u{3}\\\"🐳".repeat(1320));
    let mut written = Vec::new();
    for index in 0..4 {
        written.push(handle_of(
            &env.call(
                "core_remember",
                json!({
                    "title": format!("needle {index}"), "body": body, "tags": ["bounded"]
                }),
            )
            .await?,
        )?);
    }
    written.reverse();
    // This text fits the character limit but exceeds the JSON byte limit.
    // The cursor advances past this hit, so its tail needs an exact read.
    assert!(body.chars().count() < 8000 && serde_json::to_vec(&body)?.len() > 32 * 1024);
    let limited = super::host_authz(&env.owner, super::palette_of(&["core_search_memories"]));
    let page = env
        .call_as_member(
            env.owner,
            &limited,
            "core_search_memories",
            json!({"query":"needle", "mode":"lexical", "limit":1, "include_body":true}),
        )
        .await?;
    assert!(serde_json::to_vec(&page)?.len() <= 32 * 1024);
    assert!(page["next_cursor"].is_string());
    assert_eq!(page["memories"][0]["body_truncated"], true);
    assert!(page["omitted"].to_string().contains("body_truncated"));
    assert_search_only_recovery(&page);
    for mut args in [
        json!({}),
        json!({"query":"needle"}),
        json!({"query":"needle", "mode":"lexical", "order":"recency"}),
    ] {
        args["include_body"] = json!(true);
        args["tags"] = json!([" BOUNDED "]);
        let mut actual = Vec::new();
        for _ in 0..written.len() {
            let page = env.call("core_search_memories", args.clone()).await?;
            assert_page(&page);
            let hit = &page["memories"][0];
            assert_eq!(hit["body_truncated"], true);
            let prefix = hit["body"].as_str().unwrap();
            assert!(!prefix.is_empty() && prefix.len() < body.len() && body.starts_with(prefix));
            assert!(page["omitted"].to_string().contains("uri"));
            assert!(!page["omitted"].to_string().contains("batch read access"));
            let hydrated = env.read(hit["uri"].as_str().unwrap()).await?;
            assert_eq!(hydrated["memory"], hit["memory"]);
            assert_eq!(hydrated["body"], body);
            actual.extend(ids(&page));
            if page["has_more"] == false {
                break;
            }
            args["cursor"] = page["next_cursor"].clone();
        }
        assert_eq!(actual, written, "tied scores resume by descending ID");
    }
    env.shutdown().await;
    Ok(())
}

fn assert_turn_recovery(page: &Value) {
    let advice = page["omitted"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .find(|line| line.contains("conversation_id"))
        .expect("omitted turn metadata");
    if page["memories"][0]["uri"].is_string() {
        assert!(
            advice.contains("uri") && !advice.contains("access"),
            "{advice}"
        );
    } else {
        assert!(
            advice.contains("single-memory") && advice.contains("batch read access"),
            "{advice}"
        );
        assert!(!advice.contains("uri") && !page.to_string().contains("proxiima://"));
        assert_search_only_recovery(page);
    }
    assert!(advice.contains("exact version"), "{advice}");
}

#[tokio::test]
async fn an_unrepresentable_conversation_id_is_read_in_full_by_its_version()
-> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new("proxiima_search_long_turn").await?;
    let conversation = format!("codex/{}", "🍏".repeat(10000));
    let tail = "needle at the end";
    let body = format!("{}{tail}", "x".repeat(4096 - tail.len()));
    let turn = env
        .call(
            "core_record_utterance",
            json!({
                "conversation_id": conversation, "speaker": "user", "text": body,
                "observed_at": "2026-03-04T09:30:00Z"
            }),
        )
        .await?;
    let page = env
        .call(
            "core_search_memories",
            json!({
                "schema_id": "core/utterance-v1"
            }),
        )
        .await?;
    assert_page(&page);
    let hit = &page["memories"][0];
    assert_eq!(hit["memory"], turn["handle"]);
    assert_eq!(hit["occurred_at"], "2026-03-04T09:30:00Z");
    assert_eq!(hit["schema_id"], "core/utterance-v1");
    assert!(hit.get("turn").is_none());
    assert!(page["omitted"].to_string().contains("conversation_id"));
    let full = env.read(hit["uri"].as_str().unwrap()).await?;
    assert_eq!(full["turn"]["conversation_id"], conversation);
    // With no resource reads and no next page, this hit is the only
    // chance to return the requested text once the turn is omitted.
    let limited = super::host_authz(&env.owner, super::palette_of(&["core_search_memories"]));
    let page = env
        .call_as_member(
            env.owner,
            &limited,
            "core_search_memories",
            json!({"schema_id":"core/utterance-v1", "limit":1, "include_body":true}),
        )
        .await?;
    assert!(serde_json::to_vec(&page)?.len() <= 32 * 1024);
    assert_eq!(page["has_more"], false);
    assert!(page["next_cursor"].is_null());
    let hit = &page["memories"][0];
    assert_eq!(hit["memory"], turn["handle"]);
    assert!(hit.get("turn").is_none());
    assert!(hit.get("uri").is_none() && !page.to_string().contains("proxiima://"));
    let text = hit["body"].as_str().ok_or("missing requested body")?;
    assert_eq!(text.len(), body.len());
    assert!(text.ends_with(tail));
    assert_eq!(text, body);
    assert!(hit.get("body_truncated").is_none(), "the body is whole");
    let omissions = page["omitted"].to_string();
    assert!(omissions.contains("conversation_id") && !omissions.contains("body_truncated"));
    assert_turn_recovery(&page);
    let target = handle_of(&turn)?;
    let source = env.interpret("Keep the reply", &target).await?;
    for scopes in [
        &["core_search_memories", "resource:memories"][..],
        &["core_search_memories"][..],
    ] {
        let authz = super::host_authz(&env.owner, super::palette_of(scopes));
        let answer = env
            .call_as_member(
                env.owner,
                &authz,
                "core_search_memories",
                json!({
                    "schema_id": "core/utterance-v1", "limit": 1,
                    "include_body": false, "neighbor_edges": "structural"
                }),
            )
            .await?;
        assert!(serde_json::to_vec(&answer)?.len() <= 32 * 1024);
        assert!(answer["memories"][0].get("turn").is_none());
        assert_eq!(
            answer["neighbor_edges"],
            json!([{"source":source, "target":target, "kind":"reference"}])
        );
        let advice = answer["omitted"].to_string();
        assert!(advice.contains("conversation_id"));
        assert!(!advice.contains("neighbor edges") && !advice.contains("fewer hits"));
        let wire = answer.to_string();
        assert!(!wire.contains("proxiima://memory/") && !wire.contains("?neighbor_edges="));
        assert_eq!(
            wire.contains("proxiima://memories?ids="),
            scopes.contains(&"resource:memories")
        );
        assert_turn_recovery(&answer);
        if scopes.contains(&"resource:memories") {
            let uri = answer["memories"][0]["uri"]
                .as_str()
                .ok_or("batch address")?;
            let read = env.read_as_member(env.owner, &authz, uri).await?;
            assert_eq!(read["memories"][0]["memory"], target);
            assert_eq!(read["memories"][0]["turn"]["conversation_id"], conversation);
        }
    }
    env.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn the_edge_hint_reads_a_fork_copy_that_alone_has_the_missing_reference()
-> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new("proxiima_search_fork_edges").await?;
    let mut ids = Vec::new();
    for key in ["a", "b"] {
        let turn = env
            .call(
                "core_record_utterance",
                json!({
                    "conversation_id": format!("codex/{}", key.repeat(12 * 1024)),
                    "speaker": "user", "text": "amethyst harbour",
                    "observed_at": "2021-03-02T11:00:00Z", "idempotency_key":key
                }),
            )
            .await?;
        ids.push(handle_of(&turn)?);
    }
    let mut sources = HashSet::new();
    for index in 0..100 {
        sources.insert(
            env.interpret(&format!("Interpretation {index}"), &ids[1])
                .await?,
        );
    }
    let authz = super::host_authz(
        &env.owner,
        super::palette_of(&["core_search_memories", "resource:memory"]),
    );
    let page = env
        .call_as_member(
            env.owner,
            &authz,
            "core_search_memories",
            json!({
                "query":"amethyst", "mode":"lexical", "limit":1,
                "include_body":false, "neighbor_edges":"structural"
            }),
        )
        .await?;
    assert!(serde_json::to_vec(&page)?.len() <= 32 * 1024);
    let shown = &page["conversations"]["turns"][0];
    assert_eq!(shown["memory"], ids[0]);
    assert_eq!(shown["copies"][0]["memory"], ids[1]);
    let sample = page["neighbor_edges"].as_array().ok_or("edge sample")?;
    assert!(!sample.is_empty() && sample.len() < sources.len());
    for edge in sample {
        assert_eq!(edge["target"], ids[1]);
        assert!(sources.remove(edge["source"].as_str().ok_or("source")?));
    }
    let main_uri = shown["uri"].as_str().ok_or("version address")?;
    let main = env
        .read_as_member(
            env.owner,
            &authz,
            &format!("{main_uri}?neighbor_edges=structural"),
        )
        .await?;
    assert_eq!(main["neighbor_edges"], json!([]));
    let advice = page["omitted"]
        .as_array()
        .ok_or("omissions")?
        .iter()
        .filter_map(Value::as_str)
        .find(|line| line.contains("neighbor edges"))
        .ok_or("edge advice")?;
    assert!(advice.contains("copies"));
    let uri = advice
        .split_whitespace()
        .find(|word| word.starts_with("proxiima://memory/"))
        .ok_or("copy edge address")?;
    assert_eq!(
        uri,
        format!("proxiima://memory/{}?neighbor_edges=structural", ids[1])
    );
    let recovered = env.read_as_member(env.owner, &authz, uri).await?;
    assert_eq!(recovered["memory"], ids[1]);
    assert_eq!(recovered["neighbor_edges_truncated"], false);
    let edges = recovered["neighbor_edges"].as_array().ok_or("copy edges")?;
    let mut extended = page.clone();
    let mut recovered_missing = 0;
    for edge in edges {
        assert_eq!(edge["target"], ids[1]);
        if sources.remove(edge["source"].as_str().ok_or("source")?) {
            if recovered_missing == 0 {
                extended["neighbor_edges"]
                    .as_array_mut()
                    .unwrap()
                    .push(edge.clone());
            }
            recovered_missing += 1;
        }
    }
    assert!(sources.is_empty() && recovered_missing > 0);
    assert!(serde_json::to_vec(&extended)?.len() > 32 * 1024);
    env.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn an_oversized_fork_preview_pages_each_copy_by_schema()
-> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new("proxiima_search_fork").await?;
    let mut ids = HashSet::new();
    for (key, conversation) in [
        ("one", "codex/a".to_owned()),
        ("two", format!("codex/{}", "a".repeat(33000))),
    ] {
        let turn = env
            .call(
                "core_record_utterance",
                json!({
                    "conversation_id": conversation, "speaker": "user", "text": "amethyst harbour",
                    "observed_at": "2021-03-02T11:00:00Z", "idempotency_key":key
                }),
            )
            .await?;
        assert!(ids.insert(handle_of(&turn)?));
    }
    let mut args = json!({"query":"amethyst", "mode":"lexical"});
    let preview = env.call("core_search_memories", args.clone()).await?;
    assert!(serde_json::to_vec(&preview)?.len() <= 32 * 1024);
    assert_eq!(preview["memories"], json!([]));
    assert_eq!(
        preview["conversations"]["turns"].as_array().unwrap().len(),
        1
    );
    assert_eq!(preview["conversations"]["has_more"], true);
    let guidance = preview["omitted"].to_string();
    assert!(
        guidance.contains("copies")
            && guidance.contains("core/utterance-v1")
            && guidance.contains("limit=1")
    );
    args["schema_id"] = json!("core/utterance-v1");
    args["limit"] = json!(1);
    for _ in 0..2 {
        let page = env.call("core_search_memories", args.clone()).await?;
        assert_page(&page);
        let hit = &page["memories"][0];
        let id = hit["memory"].as_str().unwrap();
        assert!(ids.remove(id), "each exact version once");
        let full = env.read(hit["uri"].as_str().unwrap()).await?;
        assert_eq!(full["memory"], id);
        assert!(
            full["turn"]["conversation_id"]
                .as_str()
                .unwrap()
                .starts_with("codex/")
        );
        assert_eq!(page["has_more"], !ids.is_empty());
        args["cursor"] = page["next_cursor"].clone();
    }
    assert!(ids.is_empty());
    env.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn a_batch_only_reader_recovers_the_whole_search_body()
-> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new("proxiima_search_batch_only").await?;
    let body = "a".repeat(9000);
    let stored = env
        .call("core_remember", json!({"title":"Long note", "body":body}))
        .await?;
    let id = handle_of(&stored)?;
    for scopes in [
        &["core_search_memories", "resource:memories"][..],
        &["core_search_memories"][..],
    ] {
        let authz = super::host_authz(&env.owner, super::palette_of(scopes));
        let page = env
            .call_as_member(
                env.owner,
                &authz,
                "core_search_memories",
                json!({"include_body":true}),
            )
            .await?;
        assert!(serde_json::to_vec(&page)?.len() <= 32 * 1024);
        let hit = &page["memories"][0];
        assert_eq!(hit["memory"], id);
        assert_eq!(hit["body"].as_str().unwrap().len(), 8000);
        assert_eq!(hit["body_truncated"], true);
        assert_eq!(page["has_more"], false);
        assert!(page["next_cursor"].is_null());
        assert!(page["omitted"].to_string().contains("body_truncated"));
        let wire = page.to_string();
        assert!(!wire.contains("proxiima://memory/") && !wire.contains("?neighbor_edges="));
        if scopes.contains(&"resource:memories") {
            let uri = hit["uri"].as_str().ok_or("missing batch recovery")?;
            assert_eq!(uri, format!("proxiima://memories?ids={id}"));
            assert!(page["omitted"].to_string().contains("uri"));
            assert!(!page["omitted"].to_string().contains("batch read access"));
            let full = env.read_as_member(env.owner, &authz, uri).await?;
            assert_eq!(full["memories"][0]["memory"], id);
            assert_eq!(full["memories"][0]["body"], body);
        } else {
            assert!(hit.get("uri").is_none());
            assert!(!wire.contains("proxiima://memories?"));
            assert_search_only_recovery(&page);
        }
    }
    env.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn oversized_conversation_keeps_both_reply_lines_and_the_following_turn()
-> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new("proxiima_search_around").await?;
    let conversation = format!("codex/{}", "x".repeat(40000));
    let before = "🦋".repeat(160);
    let after = "🍎".repeat(160);
    for (speaker, text, minute) in [
        ("user", before.as_str(), 1),
        ("agent", "moonstone", 2),
        ("agent", "Choose the green one.", 3),
        ("user", after.as_str(), 4),
    ] {
        env.call(
            "core_record_utterance",
            json!({
                "conversation_id":conversation, "speaker":speaker, "text":text,
                "observed_at":format!("2021-03-02T11:0{minute}:00Z")
            }),
        )
        .await?;
    }
    let args = json!({"query":"moonstone","mode":"lexical","schema_id":"core/utterance-v1"});
    let answer = env.call("core_search_memories", args.clone()).await?;
    assert_page(&answer);
    let limited = super::host_authz(&env.owner, super::palette_of(&["core_search_memories"]));
    let restricted = env
        .call_as_member(env.owner, &limited, "core_search_memories", args)
        .await?;
    assert!(!restricted.to_string().contains("proxiima://"));
    assert!(serde_json::to_vec(&restricted)?.len() <= 32 * 1024);
    for page in [&answer, &restricted] {
        assert_turn_recovery(page);
        let hit = &page["memories"][0];
        assert_eq!(hit["replies_to"], before);
        assert_eq!(hit["person_reply"], after);
        assert!(hit.get("turn").is_none());
        assert_eq!(
            hit["next_turn"],
            json!({"speaker":"agent","line":"Choose the green one."})
        );
        let advice = page["omitted"].to_string();
        assert!(advice.contains("conversation_id"));
        assert!(!advice.contains("next_turn"));
        assert!(!advice.contains("proxiima://conversation"));
    }
    env.shutdown().await;
    Ok(())
}
