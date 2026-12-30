//! `core_recall` packet ordering and resolved-space reporting.

use super::goal_evidence_kinds::{Env, handle_of};
use super::*;

/// One line names a note, and what it says stands in its text: a recall shows
/// both, so that a short note needs no second read.
#[tokio::test]
async fn a_recall_shows_the_start_of_what_each_memory_says() {
    let env = Env::new("proxiima_recall_text")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let note = |title: &str, body: &str| {
            let args = serde_json::json!({"title": title, "body": body});
            env.call("core_remember", args)
        };
        let short = handle_of(&note("Quince harvest", "The quince harvest was 40 kg.").await?)?;
        let long_body = format!("Quince jelly: {}", "ü".repeat(400));
        let long = handle_of(&note("Quince jelly", &long_body).await?)?;
        let drawn = handle_of(
            &env.call(
                "core_derive",
                serde_json::json!({"kind": "Abstraction", "title": "Quince year",
                    "body": "It was a good year for quinces.", "source_handles": [short]}),
            )
            .await?,
        )?;
        let claim = env.interpret("Quince trees pay off", &drawn).await?;
        let turn = handle_of(
            &env.call(
                "core_record_utterance",
                serde_json::json!({"speaker": "user", "text": "Quince again",
                    "conversation_id": "q"}),
            )
            .await?,
        )?;
        env.call(
            "core_goal",
            serde_json::json!({"action": "set", "schema_id": "core/simple-text-v1",
                "title": "Quince press", "text": "Buy a quince press."}),
        )
        .await?;

        let asked = env
            .call("core_recall", serde_json::json!({"query": "quince"}))
            .await?;
        let named = env
            .call(
                "core_recall",
                serde_json::json!({"subjects": [short, long, drawn, claim, turn]}),
            )
            .await?;
        let text = |packet: &serde_json::Value, sketch: &str| {
            packet["sketches"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|row| row["sketch"] == sketch)
                .map(|row| row.get("text").cloned())
                .ok_or(format!("no {sketch} in {packet}"))
        };
        let start: String = long_body.chars().take(240).chain(['…']).collect();
        for packet in [&asked, &named] {
            for (sketch, said) in [
                ("Quince harvest", "The quince harvest was 40 kg."),
                ("Quince jelly", start.as_str()),
                ("Quince year", "It was a good year for quinces."),
            ] {
                assert_eq!(text(packet, sketch)?, Some(said.into()), "{packet}");
            }
            // A claim is its own line.
            assert_eq!(text(packet, "Quince trees pay off")?, None, "{packet}");
        }
        let press = text(&asked, "Quince press")?;
        assert_eq!(press, Some("Buy a quince press.".into()), "{asked}");
        assert_eq!(text(&named, "Quince again")?, None, "{named}");
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("a recall shows the start of each memory's text");
}

/// An agent asks first and, finding nothing, answers and lets the news go. So the
/// answer to a question ends with what is left to do, for whoever may do it.
#[tokio::test]
async fn an_answered_question_asks_for_what_is_not_stored_yet() {
    let env = Env::new("proxiima_recall_store_what_is_new")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let kiln = handle_of(
            &env.call(
                "core_remember",
                serde_json::json!({"title": "Kiln", "body": "The kiln takes nine hours."}),
            )
            .await?,
        )?;
        let asked = serde_json::json!({"query": "How long does the kiln take?"});
        let found = env.call("core_recall", asked.clone()).await?;
        assert_eq!(found["sketches"][0]["handle"], kiln.as_str(), "{found}");
        let other_words = serde_json::json!({"other_words": "Who feeds the cat?"});
        let nothing = env.call("core_recall", other_words).await?;
        assert_eq!(nothing["sketches"], serde_json::json!([]), "{nothing}");
        for answer in [&found, &nothing] {
            assert_eq!(
                answer["before_you_answer"],
                "What the user has just told you and no hit here holds is still to be stored: \
                 store what will still hold after this task with core_remember (a decision with \
                 core_decide), before you answer. What changes a stored note or decision names it \
                 in `supersedes`; what a hit already says is not stored again.",
                "{answer}"
            );
        }
        let notes_only = host_authz(&env.owner, palette_of(&["core_recall", "core_remember"]));
        let answer = env
            .call_as_member(env.owner, &notes_only, "core_recall", asked.clone())
            .await?;
        assert_eq!(
            answer["before_you_answer"],
            "What the user has just told you and no hit here holds is still to be stored: store \
             what will still hold after this task with core_remember, before you answer. What \
             changes a stored note names it in `supersedes`; what a hit already says is not \
             stored again.",
            "{answer}"
        );

        let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
        let user = env.owner.as_user();
        let guest = AuthzContext::for_subject_with_role(
            user,
            [(group, Role::viewer())],
            AuthPath::HostBearer,
        );
        let guest = verified(guest.narrowed_to_owner(group).ok_or("a guest's session")?);
        let asks_only = host_authz(&env.owner, palette_of(&["core_recall"]));
        let silent = [
            // No question, so no message that brought one, or one about Goals.
            env.call("core_recall", serde_json::json!({"subjects": [kiln]}))
                .await?,
            env.call(
                "core_recall",
                serde_json::json!({"query": "kiln", "kind": "Goal"}),
            )
            .await?,
            // The token lacks the tool, or the session a space to write to.
            env.call_as_member(env.owner, &asks_only, "core_recall", asked.clone())
                .await?,
            env.call_as_member(group, &guest, "core_recall", asked)
                .await?,
        ];
        for answer in silent {
            assert_eq!(answer.get("before_you_answer"), None, "{answer}");
        }
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("a recall asks for what is not stored yet");
}

/// What `answer` asks the agent to do before it answers.
fn left(answer: &serde_json::Value) -> Option<&str> {
    answer
        .get("before_you_answer")
        .and_then(|left| left.as_str())
}

/// A remark in passing often ends a Goal: "the fence is painted". Whoever is shown
/// that Goal and can end or change it is asked to, as long as it is open.
#[tokio::test]
async fn a_recall_that_shows_an_open_goal_asks_to_keep_it_current() {
    const LEFT: &str = "A Goal above that the user's message finishes, drops, puts off or changes \
        is out of date: set it right with core_goal before you answer.";
    let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
    let admin = OwnerId::from(UserId::new(Uuid::now_v7()));
    let env = Env::in_owner("proxiima_recall_goal_current", group, admin)
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let asked = serde_json::json!({"query": "The fence is painted."});
        let goals = serde_json::json!({"query": "fence", "kind": "Goal"});
        let before = env.call("core_recall", asked.clone()).await?;
        let news = left(&before).ok_or("nothing left")?;
        assert!(!news.contains("Goal"), "{before}");
        assert_eq!(left(&env.call("core_recall", goals.clone()).await?), None);

        let fence = serde_json::json!({"action": "set", "schema_id": "core/simple-text-v1",
            "title": "Paint the fence", "text": "Two coats of green."});
        let goal = handle_of(&env.call("core_goal", fence).await?)?;
        let shown = env.call("core_recall", asked).await?;
        assert_eq!(left(&shown), Some(format!("{news} {LEFT}").as_str()));
        let subject = serde_json::json!({"subjects": [goal]});
        let named = env.call("core_recall", subject).await?;
        assert_eq!(named["sketches"][0]["state"], "Active", "{named}");
        assert_eq!(left(&named), None, "no message brought it: {named}");

        // Who is offered an action that ends or changes it. A viewer of the group
        // works its Goals; achieving one takes writing its memory.
        let recall = async |role: Role, palette: ToolScope| {
            let user = OwnerId::from(UserId::new(Uuid::now_v7())).as_user();
            let at_group =
                AuthzContext::for_subject_with_role(user, [(group, role)], AuthPath::HostBearer)
                    .narrowed_to_owner(group)
                    .ok_or("a member's session")?;
            let member = verified(at_group.with_tool_scope(palette));
            let answer = env
                .call_as_member(group, &member, "core_recall", goals.clone())
                .await?;
            assert_eq!(answer["sketches"][0]["state"], "Active", "{answer}");
            Ok::<_, Box<dyn std::error::Error>>(left(&answer).map(str::to_owned))
        };
        for (role, action, asks) in [
            (Role::admin(), "core_goal:mark_achieved", true),
            (Role::viewer(), "core_goal:abandon", true),
            (Role::viewer(), "core_goal:pause", true),
            (Role::viewer(), "core_goal:modify", true),
            (Role::viewer(), "core_goal:mark_achieved", false),
            (Role::admin(), "core_goal:set", false),
            (Role::admin(), "core_remember", false),
        ] {
            let asked = recall(role, palette_of(&["core_recall", action])).await?;
            assert_eq!(asked.as_deref(), asks.then_some(LEFT), "{role:?} {action}");
        }

        // Somebody who only reads the one Goal cannot.
        let guest = OwnerId::from(UserId::new(Uuid::now_v7()));
        let grant = serde_json::json!({"action": "grant_access", "goal": goal,
            "subject": guest.into_inner(), "read_ceiling": "Fact", "write_ceiling": "None"});
        env.call("core_goal", grant).await?;
        let read = env.call_as(guest, "core_recall", goals.clone()).await?;
        assert_eq!(read["sketches"][0]["state"], "Active", "{read}");
        assert_eq!(left(&read), None, "{read}");

        let mut current = goal;
        for (action, state, asks) in [("pause", "Paused", true), ("abandon", "Abandoned", false)] {
            let mut step =
                serde_json::json!({"action": action, "goal": current, "reason": "Rain."});
            if action == "pause" {
                step["pending"] = "keep".into();
            }
            current = handle_of(&env.call("core_goal", step).await?)?;
            let answer = env.call("core_recall", goals.clone()).await?;
            assert_eq!(answer["sketches"][0]["state"], state, "{answer}");
            assert_eq!(left(&answer), asks.then_some(LEFT), "{answer}");
        }
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("a recall asks to keep an open Goal current");
}

#[tokio::test]
async fn recall_preserves_question_rank_order_when_capped() {
    let split_db = clone_split_core_db("proxiima_recall_question_rank")
        .await
        .expect("PG required for tests");
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let built = Proxiima::<AgentMemoryApp>::app()
        .configure(|b| {
            b.database_url(split_db.runtime_url().to_owned())
                .store_number(0)
                .platform_database_url(split_db.platform_url().to_owned())
                .owner(owner)
                .served_surface(proxiima_core::ServedSurface::All)
        })
        .build()
        .await
        .expect("host builds");
    let tools = built.host().core_mcp_tools();
    let authz = space_authz(owner, vec![owner], Role::admin());
    let call =
        |tool: &'static str, args| call_test_model_tool(&tools, authz.clone(), owner, tool, args);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        // Write weak older matches first so their UUIDv7 handles sort before
        // the strongest newest match.
        let weak_oldest = handle_of(
            &call(
                "core_remember",
                serde_json::json!({
                    "title": "Background note one",
                    "body": "Routine status log mentioning zephyr once among unrelated details about networking and storage layout."
                }),
            )
            .await?,
        )?;
        let weak_middle = handle_of(
            &call(
                "core_remember",
                serde_json::json!({
                    "title": "Background note two",
                    "body": "Another long summary mentioning zephyr once alongside unrelated deployment notes and scheduling checklists."
                }),
            )
            .await?,
        )?;
        let strong_newest = handle_of(
            &call(
                "core_remember",
                serde_json::json!({
                    "title": "Zephyr calibration checklist",
                    "body": "Zephyr calibration checklist: exact zephyr calibration parameters and zephyr calibration procedure."
                }),
            )
            .await?,
        )?;
        let cue_subject = handle_of(
            &call(
                "core_remember",
                serde_json::json!({
                    "title": "Anchor subject",
                    "body": "Unrelated cue subject."
                }),
            )
            .await?,
        )?;
        assert!(weak_oldest < strong_newest && weak_middle < strong_newest);

        let packet = call(
            "core_recall",
            serde_json::json!({
                "subjects": [cue_subject],
                "query": "zephyr calibration",
                "kind": "Fact",
                "limit": 2,
            }),
        )
        .await?;
        let sketches = packet["sketches"].as_array().ok_or("sketches")?;
        assert_eq!(sketches.len(), 2, "{packet}");
        assert_eq!(sketches[0]["handle"], cue_subject, "{packet}");
        assert_eq!(sketches[0]["reason"], "subject", "{packet}");
        assert_eq!(sketches[1]["handle"], strong_newest, "{packet}");
        assert_eq!(sketches[1]["reason"], "question", "{packet}");
        Ok(())
    }
    .await;
    built.shutdown().await;
    result.expect("recall keeps highest-ranked question hit under cap");
}

#[tokio::test]
async fn recall_output_reports_resolved_space_including_when_empty() {
    let split_db = clone_split_core_db("proxiima_recall_output_space")
        .await
        .expect("PG required for tests");
    let personal = OwnerId::from(UserId::new(Uuid::now_v7()));
    let shared = OwnerId::from(GroupId::new(Uuid::now_v7()));
    let built = Proxiima::<AgentMemoryApp>::app()
        .configure(|b| {
            b.database_url(split_db.runtime_url().to_owned())
                .store_number(0)
                .platform_database_url(split_db.platform_url().to_owned())
                .owner(personal)
                .served_surface(proxiima_core::ServedSurface::All)
        })
        .build()
        .await
        .expect("host builds");
    let tools = built.host().core_mcp_tools();
    let authz = space_authz(personal, vec![personal, shared], Role::admin());
    let authz = super::stored(split_db.name(), authz)
        .await
        .expect("roles stored");
    let call = |owner, tool: &'static str, args| {
        call_test_model_tool(&tools, authz.clone(), owner, tool, args)
    };
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let shared_space =
            server_issued_group_space_selector(&tools, authz.clone(), personal).await;
        let shared_fact = handle_of(
            &call(
                shared,
                "core_remember",
                serde_json::json!({
                    "title": "Shared-only entry",
                    "body": "quartz-signal exists only in the shared space"
                }),
            )
            .await?,
        )?;

        // Omitted `space` asks every readable space: the hit names its own,
        // and the packet's stays `current`.
        let everywhere = call(
            personal,
            "core_recall",
            serde_json::json!({"query": "quartz-signal"}),
        )
        .await?;
        assert_eq!(everywhere["space"], "current", "{everywhere}");
        assert_eq!(
            everywhere["sketches"][0]["handle"], shared_fact,
            "{everywhere}"
        );
        assert_eq!(
            everywhere["sketches"][0]["space"], shared_space,
            "{everywhere}"
        );

        // Explicit `"current"` and the session's own bare UUID both read and
        // report `"current"` alone.
        for selector in ["current".to_string(), personal.into_inner().to_string()] {
            let reply = call(
                personal,
                "core_recall",
                serde_json::json!({"query": "quartz-signal", "space": selector}),
            )
            .await?;
            assert_eq!(reply["space"], "current", "{reply}");
            assert_eq!(reply["sketches"], serde_json::json!([]), "{reply}");
        }

        // Explicit group space reports that group's key both on hits and when empty.
        let shared_hit = call(
            personal,
            "core_recall",
            serde_json::json!({"query": "quartz-signal", "space": shared_space}),
        )
        .await?;
        assert_eq!(shared_hit["space"], shared_space, "{shared_hit}");
        assert_eq!(
            shared_hit["sketches"][0]["handle"], shared_fact,
            "{shared_hit}"
        );

        let shared_empty = call(
            personal,
            "core_recall",
            serde_json::json!({"query": "unmatchedtokenxyz", "space": shared_space}),
        )
        .await?;
        assert_eq!(shared_empty["space"], shared_space, "{shared_empty}");
        assert_eq!(
            shared_empty["sketches"],
            serde_json::json!([]),
            "{shared_empty}"
        );
        Ok(())
    }
    .await;
    built.shutdown().await;
    result.expect("recall reports resolved space for current and group calls");
}

/// #805: recall's question search leaves out the schemas their contracts
/// declare out of recall (`Proxiima.Query.questionReadsSchema`), raw
/// conversation turns among them, which stand apart. A search naming the
/// schema id finds the turns among its memories, and recall by subjects still
/// reads one.
#[tokio::test]
#[allow(clippy::too_many_lines)] // one fixture: notes and turns, two reads compared
async fn recall_question_leaves_out_turns_that_a_schema_search_finds() {
    const TURNS: &str = "core/utterance-v1";
    let split_db = clone_split_core_db("proxiima_recall_leaves_out_turns")
        .await
        .expect("PG required for tests");
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let built = Proxiima::<AgentMemoryApp>::app()
        .configure(|b| {
            b.database_url(split_db.runtime_url().to_owned())
                .store_number(0)
                .platform_database_url(split_db.platform_url().to_owned())
                .owner(owner)
                .served_surface(proxiima_core::ServedSurface::All)
        })
        .build()
        .await
        .expect("host builds");
    let tools = built.host().core_mcp_tools();
    let authz = space_authz(owner, vec![owner], Role::admin());
    let call =
        |tool: &'static str, args| call_test_model_tool(&tools, authz.clone(), owner, tool, args);
    let handles = |page: &serde_json::Value, list: &str, field: &str| -> Vec<String> {
        page[list]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| row[field].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let mut notes = Vec::new();
        for body in [
            "Heliograph relay: the heliograph relay moved to the north ridge.",
            "Heliograph relay maintenance happens every second week.",
        ] {
            notes.push(handle_of(
                &call(
                    "core_remember",
                    serde_json::json!({"title": "Heliograph relay", "body": body}),
                )
                .await?,
            )?);
        }
        let mut turns = Vec::new();
        for (n, text) in [
            "Where is the heliograph relay now?",
            "The heliograph relay, the heliograph relay: say it again.",
        ]
        .into_iter()
        .enumerate()
        {
            turns.push(handle_of(
                &call(
                    "core_record_utterance",
                    serde_json::json!({"speaker": "user", "conversation_id": "relay",
                        "text": text, "idempotency_key": format!("relay-turn-{n}")}),
                )
                .await?,
            )?);
        }
        let question = "heliograph relay";
        let search = |exclude: Vec<&str>, schema_id: Option<&str>| {
            call(
                "core_search_memories",
                serde_json::json!({"query": question, "mode": "lexical", "limit": 16,
                    "exclude_schema_ids": exclude, "schema_id": schema_id}),
            )
        };

        // The turns match the question: a search answers them apart.
        let everything = search(Vec::new(), None).await?;
        let everything = handles(&everything["conversations"], "turns", "memory");
        for turn in &turns {
            assert!(everything.contains(turn), "{turn} in {everything:?}");
        }

        let packet = call(
            "core_recall",
            serde_json::json!({"query": question, "limit": 16}),
        )
        .await?;
        assert_eq!(packet["degraded_to_lexical"], true, "{packet}");
        let recalled = handles(&packet, "sketches", "handle");
        // Recall's list equals a search that leaves the turns out.
        let without_turns = handles(&search(vec![TURNS], None).await?, "memories", "memory");
        assert_eq!(recalled, without_turns, "{packet}");
        for note in &notes {
            assert!(recalled.contains(note), "{note} in {packet}");
        }
        for turn in &turns {
            assert!(!recalled.contains(turn), "{turn} in {packet}");
        }
        let mut apart = handles(&packet["conversations"], "turns", "handle");
        apart.sort();
        assert_eq!(apart, turns, "{packet}");

        // A search naming the turns' schema id finds them.
        let mut by_schema = handles(
            &search(Vec::new(), Some(TURNS)).await?,
            "memories",
            "memory",
        );
        by_schema.sort();
        let mut expected = turns.clone();
        expected.sort();
        assert_eq!(by_schema, expected);

        // Recall by subjects reads a turn.
        let by_subject = call(
            "core_recall",
            serde_json::json!({"subjects": [turns[0]], "query": question}),
        )
        .await?;
        let sketches = by_subject["sketches"].as_array().ok_or("sketches")?;
        assert_eq!(sketches[0]["handle"], turns[0], "{by_subject}");
        assert_eq!(sketches[0]["reason"], "subject", "{by_subject}");
        Ok(())
    }
    .await;
    built.shutdown().await;
    result.expect("recall leaves out turns a schema search finds");
}

async fn assert_scoped_recall_uris(
    env: &Env,
    asked: &serde_json::Value,
    fact: &str,
    goal_version: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    // Resource-scope restrictions suppress disallowed URIs without dropping kinds.
    for (palette, expect_mem, expect_goal) in [
        (&["core_recall", "resource:memory"][..], true, false),
        (&["core_recall", "resource:goal"][..], false, true),
        (&["core_recall"][..], false, false),
    ] {
        let limited = super::host_authz(&env.owner, super::palette_of(palette));
        let scoped = env
            .call_as_member(env.owner, &limited, "core_recall", asked.clone())
            .await?;
        let scoped_sketches = scoped["sketches"].as_array().ok_or("sketches")?;
        let scoped_fact = scoped_sketches
            .iter()
            .find(|row| row["handle"] == fact)
            .ok_or("scoped fact")?;
        let scoped_goal = scoped_sketches
            .iter()
            .find(|row| row["handle"] == goal_version)
            .ok_or("scoped goal")?;
        let scoped_turn = &scoped["conversations"]["turns"][0];
        assert_eq!(scoped_fact.get("uri").is_some(), expect_mem, "{palette:?}");
        assert_eq!(scoped_goal.get("uri").is_some(), expect_goal, "{palette:?}");
        assert_eq!(scoped_turn.get("uri").is_some(), expect_mem, "{palette:?}");
        assert_eq!(scoped_fact["kind"], "Fact");
        assert_eq!(scoped_goal["kind"], "Goal");
        assert_eq!(scoped_turn["kind"], "Fact");
    }

    // Unrelated caller sees nothing (no visibility widening).
    let stranger = OwnerId::from(UserId::new(Uuid::now_v7()));
    let hidden = env.call_as(stranger, "core_recall", asked.clone()).await?;
    assert_eq!(hidden["sketches"], serde_json::json!([]), "{hidden}");
    assert_eq!(
        hidden["conversations"]["turns"],
        serde_json::json!([]),
        "{hidden}"
    );
    Ok(())
}

/// Every recalled item carries a usable resource URI and explicit Goal vs
/// memory `kind` under the caller's resource scope, while keeping sketches and
/// turns short and never widening visibility.
#[tokio::test]
async fn recall_projects_usable_uris_for_goals_memories_and_turns_within_scope() {
    let env = Env::new("proxiima_recall_uris")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let long_body = format!("Bramble orchard note: {}", "b".repeat(400));
        let fact = handle_of(
            &env.call(
                "core_remember",
                serde_json::json!({"title": "Bramble orchard", "body": long_body}),
            )
            .await?,
        )?;
        let long_goal = format!("Prune the bramble orchard: {}", "g".repeat(400));
        let goal = env
            .call(
                "core_goal",
                serde_json::json!({
                    "action": "set",
                    "schema_id": "core/simple-text-v1",
                    "title": "Bramble orchard plan",
                    "text": long_goal,
                }),
            )
            .await?;
        let goal_series = goal["goal_handle"]
            .as_str()
            .ok_or("goal_handle")?
            .to_owned();
        let goal_version = handle_of(&goal)?;
        let turn = handle_of(
            &env.call(
                "core_record_utterance",
                serde_json::json!({
                    "speaker": "user",
                    "conversation_id": "bramble/1",
                    "text": "Remember to check the bramble orchard fence before autumn.",
                }),
            )
            .await?,
        )?;

        let asked = serde_json::json!({"query": "bramble orchard"});
        let packet = env.call("core_recall", asked.clone()).await?;
        let sketches = packet["sketches"].as_array().ok_or("sketches")?;
        let find = |handle: &str| {
            sketches
                .iter()
                .find(|row| row["handle"] == handle)
                .ok_or_else(|| format!("missing {handle} in {packet}"))
        };

        let fact_row = find(&fact)?;
        assert_eq!(fact_row["kind"], "Fact", "{fact_row}");
        let fact_uri = fact_row["uri"].as_str().ok_or("fact uri")?;
        assert_eq!(fact_uri, format!("proxiima://memory/{fact}"));
        assert!(
            fact_row["text"]
                .as_str()
                .is_some_and(|t| t.ends_with('…') && t.chars().count() <= 241),
            "recalled memory text stays short: {fact_row}"
        );
        let read_fact = env.read(fact_uri).await?;
        assert_eq!(read_fact["memory"], fact, "{read_fact}");

        let goal_row = find(&goal_version)?;
        assert_eq!(goal_row["kind"], "Goal", "{goal_row}");
        let goal_uri = goal_row["uri"].as_str().ok_or("goal uri")?;
        assert_eq!(goal_uri, format!("proxiima://goal/{goal_series}"));
        assert!(
            goal_row["text"]
                .as_str()
                .is_some_and(|t| t.ends_with('…') && t.chars().count() <= 241),
            "recalled goal text stays short: {goal_row}"
        );
        let read_goal = env.read(goal_uri).await?;
        assert_eq!(read_goal["handle"], goal_series, "{read_goal}");

        let turn_row = &packet["conversations"]["turns"][0];
        assert_eq!(turn_row["handle"], turn, "{turn_row}");
        assert_eq!(turn_row["kind"], "Fact", "{turn_row}");
        let turn_uri = turn_row["uri"].as_str().ok_or("turn uri")?;
        assert_eq!(turn_uri, format!("proxiima://memory/{turn}"));
        let read_turn = env.read(turn_uri).await?;
        assert_eq!(read_turn["memory"], turn, "{read_turn}");

        assert_scoped_recall_uris(&env, &asked, &fact, &goal_version).await
    }
    .await;
    env.shutdown().await;
    result.expect("recall projects usable URIs within scope");
}
