//! #479 items 2 and 3: a memory reads the same wherever it is reached from.
//! A by-id or batch read reports the memory's own space, not the caller's,
//! and a search hit and a by-id read of one memory report the same body and
//! tags, both derived from the schema's search declaration.

use super::goal_evidence_kinds::{Env, handle_of};
use super::*;
use proxiima_core::catalog::core_tools::{
    get_memory::GetMemoryOutput, recall::RecallOutput, think::ThinkOutput,
    walk_memory_lineage::WalkMemoryLineageOutput,
};

fn find<'a>(rows: &'a serde_json::Value, list: &str, handle: &str) -> &'a serde_json::Value {
    rows[list]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["memory"] == handle))
        .unwrap_or_else(|| panic!("{handle} in {list}: {rows}"))
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one fixture: spaces, follow-up write, body, tag and field parity
async fn a_memory_reads_the_same_from_search_and_by_id() {
    let split_db = clone_split_core_db("proxiima_core_memory_reads_alike")
        .await
        .expect("PG required for tests");
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );

    let result: Result<(), Box<dyn std::error::Error>> = async {
        let personal = OwnerId::from(UserId::new(Uuid::now_v7()));
        let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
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
        let tools = built.host().core_mcp_tools();
        let authz = super::stored(
            split_db.name(),
            space_authz(personal, vec![personal, group], Role::admin()),
        )
        .await?;
        let shared = server_issued_group_space_selector(&tools, authz.clone(), personal).await;
        assert_eq!(shared, group.to_string());
        let call = |name: &'static str, args: serde_json::Value| {
            call_test_model_tool(&tools, authz.clone(), personal, name, args)
        };
        let read = |uri: String| {
            let (tools, authz) = (&tools, authz.clone());
            async move { read_test_model_resource(tools, authz, personal, &uri).await }
        };
        let handle = |value: serde_json::Value| -> Result<String, Box<dyn std::error::Error>> {
            Ok(value["handle"].as_str().ok_or("handle")?.to_owned())
        };

        let m_p = handle(
            call(
                "core_remember",
                serde_json::json!({"space":"current","title":"alike personal",
                    "body":"alikeneedle personal note","tags":["alike"]}),
            )
            .await?,
        )?;
        let m_g = handle(
            call(
                "core_remember",
                serde_json::json!({"space":shared.clone(),"title":"alike group",
                    "body":"alikeneedle group note","tags":["grp"]}),
            )
            .await?,
        )?;

        // Item 2: the reported space is the memory's own.
        let by_id = read(format!("proxiima://memory/{m_g}")).await?;
        assert_eq!(
            by_id["space"], shared,
            "a group memory reports the group: {by_id}"
        );
        assert_eq!(by_id["owner"], group.to_string());
        let batch = read(format!("proxiima://memories?ids={m_p},{m_g}")).await?;
        assert_eq!(
            find(&batch, "memories", &m_p)["space"],
            "current",
            "{batch}"
        );
        assert_eq!(find(&batch, "memories", &m_g)["space"], shared, "{batch}");
        assert_eq!(
            find(&batch, "memories", &m_p)["owner"],
            personal.to_string()
        );
        assert_eq!(find(&batch, "memories", &m_g)["owner"], group.to_string());
        let group_current = read_test_model_resource(
            &tools,
            authz.clone(),
            group,
            &format!("proxiima://memory/{m_g}"),
        )
        .await?;
        assert_eq!(group_current["space"], "current");
        assert_eq!(group_current["owner"], group.to_string());

        // A follow-up write to the reported space lands with the group.
        let reported = by_id["space"].as_str().ok_or("space")?.to_owned();
        let follow_up = handle(
            call(
                "core_remember",
                serde_json::json!({"space":reported,"title":"alike follow-up",
                    "body":"alikeneedle follow-up note","tags":[]}),
            )
            .await?,
        )?;
        let follow_read = read(format!("proxiima://memory/{follow_up}")).await?;
        assert_eq!(follow_read["space"], shared, "{follow_read}");
        let in_group = call(
            "core_search_memories",
            serde_json::json!({"query":"alikeneedle","mode":"lexical","kind":"Fact",
                "spaces":[shared.clone()],"limit":10}),
        )
        .await?;
        let hit = find(&in_group, "memories", &follow_up);
        assert_eq!(
            hit["space"], shared,
            "a search hit reports the searched space"
        );

        // Item 3: an interpretation's body is its claim, in search and by id.
        let claim = "alikeclaim the personal note is a stance";
        let m_i = handle(
            call(
                "core_interpret",
                serde_json::json!({"claim":claim,"confidence":70,"subjects":[m_p.clone()]}),
            )
            .await?,
        )?;
        let search = |query: &'static str, kind: &'static str| {
            call(
                "core_search_memories",
                serde_json::json!({"query":query,"mode":"lexical","kind":kind,
                    "include_body":true,"limit":10}),
            )
        };
        let perspectives = search("alikeclaim", "Perspective").await?;
        let interpretation_hit = find(&perspectives, "memories", &m_i).clone();
        assert_eq!(interpretation_hit["body"], claim, "{perspectives}");
        let interpretation_read = read(format!("proxiima://memory/{m_i}")).await?;
        assert_eq!(interpretation_read["body"], claim, "{interpretation_read}");

        // Parity: the same memory reports the same body and tags either way.
        let facts_for = |query: &'static str| search(query, "Fact");
        let facts = facts_for("alikeneedle").await?;
        let note_hit = find(&facts, "memories", &m_p).clone();
        let note_read = read(format!("proxiima://memory/{m_p}")).await?;
        assert_eq!(note_hit["tags"], serde_json::json!(["alike"]), "{facts}");
        for (hit, read) in [
            (&note_hit, &note_read),
            (&interpretation_hit, &interpretation_read),
        ] {
            assert_eq!(hit["body"], read["body"], "body parity: {hit} vs {read}");
            let tags = hit.get("tags").cloned().unwrap_or(serde_json::json!([]));
            assert_eq!(tags, read["tags"], "tag parity: {hit} vs {read}");
        }

        // A recorded utterance carries its question as its title: a hit whose
        // text begins with it does not repeat it.
        let question = "alikequestion what is the plan?";
        let m_u = handle(
            call(
                "core_record_utterance",
                serde_json::json!({"speaker":"user","conversation_id":"alike",
                    "text":format!("{question}\nand a second line")}),
            )
            .await?,
        )?;
        let asked = facts_for("alikequestion").await?;
        let utterance_hit = find(&asked["conversations"], "turns", &m_u).clone();
        let text = utterance_hit["body"].as_str().unwrap_or_default();
        assert!(text.starts_with(question), "{utterance_hit}");
        assert_eq!(utterance_hit.get("title"), None, "{utterance_hit}");
        // A turn's hit shows who spoke and in which conversation in `turn`
        // alone; neither schema offers `fields`.
        assert_eq!(utterance_hit["turn"]["speaker"], "user", "{utterance_hit}");
        assert_eq!(
            utterance_hit["turn"]["conversation_id"], "alike",
            "{utterance_hit}"
        );
        let utterance_read = read(format!("proxiima://memory/{m_u}")).await?;
        assert_eq!(utterance_read["title"], question, "{utterance_read}");

        built.shutdown().await;
        Ok(())
    }
    .await;

    result.expect("memory read parity test failed");
}

/// #676: every memory item a walk or recall names carries its own space, the
/// key a by-id read reports, whichever space the walk started from.
#[tokio::test]
#[allow(clippy::too_many_lines)] // one fixture: two spaces, three walks, one recall
async fn lineage_think_and_recall_name_each_memorys_own_space() {
    let split_db = clone_split_core_db("proxiima_core_walk_spaces")
        .await
        .expect("PG required for tests");
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );

    let result: Result<(), Box<dyn std::error::Error>> = async {
        let personal = OwnerId::from(UserId::new(Uuid::now_v7()));
        let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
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
        let tools = built.host().core_mcp_tools();
        let authz = super::stored(
            split_db.name(),
            space_authz(personal, vec![personal, group], Role::admin()),
        )
        .await?;
        let shared = server_issued_group_space_selector(&tools, authz.clone(), personal).await;
        let call = |name: &'static str, args: serde_json::Value| {
            call_test_model_tool(&tools, authz.clone(), personal, name, args)
        };
        let read = |uri: String| {
            let (tools, authz) = (&tools, authz.clone());
            async move { read_test_model_resource(tools, authz, personal, &uri).await }
        };
        let handle = |value: serde_json::Value| -> Result<String, Box<dyn std::error::Error>> {
            Ok(value["handle"].as_str().ok_or("handle")?.to_owned())
        };

        let m_p = handle(
            call(
                "core_remember",
                serde_json::json!({"space":"current","title":"walk personal",
                    "body":"walkspace personal note","tags":[]}),
            )
            .await?,
        )?;
        let m_g = handle(
            call(
                "core_remember",
                serde_json::json!({"space":shared.clone(),"title":"walk group",
                    "body":"walkspace group note","tags":[]}),
            )
            .await?,
        )?;
        // Written to the group, grounded in a memory of each space.
        let derived = handle(
            call(
                "core_derive",
                serde_json::json!({"space":shared.clone(),"kind":"Abstraction",
                    "title":"walk pattern","body":"walkspace pattern","tags":[],
                    "source_handles":[m_p.clone(), m_g.clone()],"model_id":"test-model"}),
            )
            .await?,
        )?;
        let expected = [
            (m_p.clone(), serde_json::json!("current")),
            (m_g.clone(), serde_json::json!(shared.clone())),
            (derived.clone(), serde_json::json!(shared.clone())),
        ];
        for (memory, space) in &expected {
            // The anchor: a by-id read says the same.
            let by_id = read(format!("proxiima://memory/{memory}")).await?;
            assert_eq!(&by_id["space"], space, "{by_id}");
        }
        let space_of = |rows: &serde_json::Value, list: &str, key: &str, memory: &str| {
            rows[list]
                .as_array()
                .and_then(|rows| rows.iter().find(|row| row[key] == memory))
                .map_or_else(
                    || panic!("{memory} in {list}: {rows}"),
                    |row| row["space"].clone(),
                )
        };

        let ancestors = read(format!("proxiima://memory/{derived}/lineage")).await?;
        for (memory, space) in &expected {
            assert_eq!(
                &space_of(&ancestors, "nodes", "memory", memory),
                space,
                "ancestor lineage node {memory}: {ancestors}"
            );
        }
        let descendants = read(format!(
            "proxiima://memory/{m_p}/lineage?direction=descendants"
        ))
        .await?;
        for (memory, space) in expected.iter().filter(|(memory, _)| *memory != m_g) {
            assert_eq!(
                &space_of(&descendants, "nodes", "memory", memory),
                space,
                "descendant lineage node {memory}: {descendants}"
            );
        }

        let think = call(
            "core_think",
            serde_json::json!({"seeds":[derived.clone()],"direction":"ancestors","depth":2}),
        )
        .await?;
        for (memory, space) in &expected {
            assert_eq!(
                &space_of(&think, "visits", "handle", memory),
                space,
                "think visit {memory}: {think}"
            );
        }
        let below = call(
            "core_think",
            serde_json::json!({"seeds":[m_p.clone()],"direction":"descendants","depth":1}),
        )
        .await?;
        assert_eq!(
            space_of(&below, "visits", "handle", &derived),
            serde_json::json!(shared),
            "{below}"
        );

        let recall = call(
            "core_recall",
            serde_json::json!({"subjects":[m_p.clone(), m_g.clone(), derived.clone()]}),
        )
        .await?;
        assert_eq!(recall["space"], "current", "{recall}");
        for (memory, space) in &expected {
            assert_eq!(
                &space_of(&recall, "sketches", "handle", memory),
                space,
                "recall sketch {memory}: {recall}"
            );
        }

        // An embedder parses each of these answers into its published type.
        serde_json::from_value::<WalkMemoryLineageOutput>(ancestors)?;
        serde_json::from_value::<WalkMemoryLineageOutput>(descendants)?;
        serde_json::from_value::<ThinkOutput>(think)?;
        serde_json::from_value::<ThinkOutput>(below)?;
        serde_json::from_value::<RecallOutput>(recall)?;
        serde_json::from_value::<GetMemoryOutput>(
            read(format!("proxiima://memory/{derived}")).await?,
        )?;

        built.shutdown().await;
        Ok(())
    }
    .await;

    result.expect("walk and recall space test failed");
}

/// Every read of a turn carries the same `turn`; a time nobody sent and a
/// tool the ID does not name read `null`, and a note has no `turn` at all.
#[tokio::test]
#[allow(clippy::too_many_lines)] // three turns, each through every read
async fn every_read_of_a_turn_carries_the_same_turn() {
    let split_db = clone_split_core_db("proxiima_core_turn_reads_alike")
        .await
        .expect("PG required for tests");
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );

    let result: Result<(), Box<dyn std::error::Error>> = async {
        let personal = OwnerId::from(UserId::new(Uuid::now_v7()));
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
        let tools = built.host().core_mcp_tools();
        let authz = space_authz(personal, vec![personal], Role::admin());
        let call = |name: &'static str, args: serde_json::Value| {
            call_test_model_tool(&tools, authz.clone(), personal, name, args)
        };
        let read = |uri: String| {
            let (tools, authz) = (&tools, authz.clone());
            async move { read_test_model_resource(tools, authz, personal, &uri).await }
        };

        let said = "2026-11-02T08:15:00Z";
        let cases = [
            ("codex/alike-one", Some(said), serde_json::json!("codex")),
            ("codex/alike-two", None, serde_json::json!("codex")),
            ("export-november", Some(said), serde_json::Value::Null),
        ];
        let mut recorded = Vec::new();
        for (conversation, sent, tool) in cases {
            let mut args = serde_json::json!({"speaker": "agent",
                "conversation_id": conversation,
                "text": format!("turnneedle in {conversation}")});
            if let Some(sent) = sent {
                args["observed_at"] = serde_json::json!(sent);
            }
            let handle = call("core_record_utterance", args).await?["handle"]
                .as_str()
                .ok_or("handle")?
                .to_owned();
            let expected = serde_json::json!({"speaker": "agent",
                "conversation_id": conversation, "tool": tool, "said_at": sent});
            recorded.push((conversation, handle, expected));
        }
        let note = call(
            "core_remember",
            serde_json::json!({"title": "turnneedle note", "body": "turnneedle note",
                "tags": []}),
        )
        .await?["handle"]
            .as_str()
            .ok_or("handle")?
            .to_owned();

        let ranked = call(
            "core_search_memories",
            serde_json::json!({"query": "turnneedle", "mode": "lexical", "limit": 10}),
        )
        .await?;
        let named = call(
            "core_search_memories",
            serde_json::json!({"query": "turnneedle", "mode": "lexical", "limit": 10,
                "schema_id": "core/utterance-v1"}),
        )
        .await?;
        let listed = call(
            "core_search_memories",
            serde_json::json!({"order": "recency", "limit": 10}),
        )
        .await?;
        let subjects: Vec<&str> = recorded
            .iter()
            .map(|(_, handle, _)| handle.as_str())
            .chain([note.as_str()])
            .collect();
        let recalled = call(
            "core_recall",
            serde_json::json!({"query": "turnneedle", "subjects": subjects}),
        )
        .await?;
        serde_json::from_value::<RecallOutput>(recalled.clone())?;
        let sketched = |list: &serde_json::Value, handle: &str| -> serde_json::Value {
            list.as_array()
                .into_iter()
                .flatten()
                .find(|row| row["handle"] == handle)
                .unwrap_or_else(|| panic!("{handle} in {list}"))
                .clone()
        };
        let ids = recorded
            .iter()
            .map(|(_, handle, _)| handle.as_str())
            .chain([note.as_str()])
            .collect::<Vec<_>>()
            .join(",");
        let batch = read(format!("proxiima://memories?ids={ids}")).await?;
        for (conversation, handle, expected) in &recorded {
            let by_handle = read(format!("proxiima://memory/{handle}")).await?;
            serde_json::from_value::<GetMemoryOutput>(by_handle.clone())?;
            let id = conversation.replace('/', "%2F");
            let by_id = read(format!("proxiima://conversation?id={id}")).await?;
            let from = read(format!("proxiima://conversation?from={handle}")).await?;
            for (name, turn) in [
                (
                    "ranked",
                    &find(&ranked["conversations"], "turns", handle)["turn"],
                ),
                ("named", &find(&named, "memories", handle)["turn"]),
                ("listed", &find(&listed, "memories", handle)["turn"]),
                ("by handle", &by_handle["turn"]),
                ("batch", &find(&batch, "memories", handle)["turn"]),
                ("by id", &find(&by_id, "turns", handle)["turn"]),
                ("from", &find(&from, "turns", handle)["turn"]),
            ] {
                assert_eq!(turn, expected, "{name} read of {conversation}");
            }
            // A recall leaves the conversation out.
            let mut said_by = expected.clone();
            said_by
                .as_object_mut()
                .and_then(|turn| turn.remove("conversation_id"))
                .ok_or("a turn names its conversation")?;
            for list in [&recalled["conversations"]["turns"], &recalled["sketches"]] {
                assert_eq!(sketched(list, handle)["turn"], said_by, "{conversation}");
            }
        }
        let by_handle = read(format!("proxiima://memory/{note}")).await?;
        for row in [
            find(&ranked, "memories", &note),
            find(&listed, "memories", &note),
            find(&batch, "memories", &note),
            &sketched(&recalled["sketches"], &note),
            &by_handle,
        ] {
            assert_eq!(row.get("turn"), None, "{row}");
        }

        built.shutdown().await;
        Ok(())
    }
    .await;

    result.expect("turn read parity test failed");
}

/// A recall sketch carries the dates the memory's other reads give it, however
/// the recall reached it: a Fact observed before it was stored, a conclusion
/// and a stance over it, and a Goal changed after it was set.
#[tokio::test]
async fn a_recall_sketch_carries_the_dates_of_the_other_reads() {
    let env = Env::new("proxiima_core_recall_dates")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let observed = "2026-03-01T09:00:00Z";
        let fact = handle_of(
            &env.call(
                "core_remember",
                serde_json::json!({"title": "datedrecall note", "body": "datedrecall note",
                    "tags": [], "observed_at": observed}),
            )
            .await?,
        )?;
        let conclusion = env.derive("datedrecall conclusion", &fact).await?;
        let stance = env.interpret("datedrecall stance", &fact).await?;
        let set = handle_of(&env.set_goal(&[&fact], &stance, "datedrecall-set").await?)?;
        let goal = handle_of(&env.modify_goal(&set, None, "datedrecall-changed").await?)?;

        let row = |answer: &serde_json::Value, list: &str, key: &str, id: &str| {
            answer[list]
                .as_array()
                .and_then(|rows| rows.iter().find(|row| row[key] == id))
                .cloned()
                .unwrap_or_else(|| panic!("{id} in {list}: {answer}"))
        };
        let dates =
            |row: &serde_json::Value| (row["created_at"].clone(), row["occurred_at"].clone());

        let asked = env
            .call("core_recall", serde_json::json!({"query": "datedrecall"}))
            .await?;
        for memory in [&fact, &conclusion, &stance] {
            let by_id = env.read(&format!("proxiima://memory/{memory}")).await?;
            assert!(by_id["created_at"].is_string(), "{by_id}");
            assert_eq!(by_id["occurred_at"].is_string(), memory == &fact, "{by_id}");
            let sketch = row(&asked, "sketches", "handle", memory);
            assert_eq!(dates(&sketch), dates(&by_id), "{sketch}");
        }

        let named = env
            .call("core_recall", serde_json::json!({"subjects": [fact]}))
            .await?;
        let subject = row(&named, "sketches", "handle", &fact);
        assert_eq!(subject["reason"], "subject", "{subject}");
        assert_eq!(subject["occurred_at"], observed, "{subject}");
        assert_ne!(subject["created_at"], subject["occurred_at"], "{subject}");

        let goals = env.read("proxiima://goals?include_text=true").await?;
        let read = row(&goals, "goals", "goal", &goal);
        assert_ne!(read["changed_at"], read["set_at"], "{read}");
        let sketch = row(&asked, "sketches", "handle", &goal);
        assert_eq!(
            dates(&sketch),
            (read["changed_at"].clone(), serde_json::Value::Null),
            "{sketch}"
        );
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("recall dates match the other reads");
}
