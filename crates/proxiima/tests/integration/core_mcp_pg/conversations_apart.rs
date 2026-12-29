//! Conversation turns stand apart from the memories of a search and a recall,
//! each message once, and only to those who may read its space.

use super::goal_evidence_kinds::{Env, handle_of};
use super::{GroupId, OwnerId, Role, UserId, Uuid};
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const SEARCH: &str = "core_search_memories";
const RECALL: &str = "core_recall";
const SAY: &str = "core_record_utterance";
const TURNS: &str = "core/utterance-v1";

fn day(number: i64) -> String {
    (OffsetDateTime::UNIX_EPOCH + Duration::days(20_000 + number))
        .format(&Rfc3339)
        .expect("RFC 3339")
}

fn turn(conversation: &str, text: &str, said: Option<i64>) -> Value {
    let mut turn = json!({"conversation_id": conversation, "speaker": "user", "text": text});
    if let Some(said) = said {
        turn["observed_at"] = json!(day(said));
    }
    turn
}

async fn say(env: &Env, conversation: &str, text: &str, said: Option<i64>) -> TestResult<String> {
    handle_of(&env.call(SAY, turn(conversation, text, said)).await?)
}

fn members(list: &Value, field: &str) -> Vec<String> {
    list.as_array()
        .expect("a list")
        .iter()
        .map(|row| row[field].as_str().expect(field).to_owned())
        .collect()
}

fn apart(answer: &Value, field: &str) -> Vec<String> {
    members(&answer["conversations"]["turns"], field)
}

/// A search with a query answers the same memories whether or not better
/// matching turns are stored, on every page, and answers those turns apart.
#[tokio::test]
#[allow(clippy::too_many_lines)] // one corpus, asked before and after the turns are stored
async fn stored_turns_move_no_memory_of_a_search() -> TestResult {
    const NOTES: usize = 6;
    let env = Env::new("proxiima_turns_apart").await?;
    for note in 0..NOTES {
        env.remember(&format!("harbour ferry timetable note {note}"))
            .await?;
    }
    let first = json!({"query": "harbour ferry timetable", "mode": "lexical", "limit": 4,
        "include_body": true});
    let hybrid = json!({"query": "harbour ferry timetable", "limit": 4});
    let question = json!({"query": "harbour ferry timetable"});
    let paged = async |env: &Env| -> TestResult<Vec<Value>> {
        let mut pages = vec![env.call(SEARCH, first.clone()).await?];
        while let Some(cursor) = pages[pages.len() - 1]["next_cursor"].as_str() {
            let mut next = first.clone();
            next["cursor"] = json!(cursor);
            pages.push(env.call(SEARCH, next).await?);
        }
        Ok(pages)
    };
    let memories =
        |pages: &[Value]| -> Vec<Value> { pages.iter().map(|p| p["memories"].clone()).collect() };
    let before = paged(&env).await?;
    let hybrid_before = env.call(SEARCH, hybrid.clone()).await?;
    let recalled_before = env.call(RECALL, question.clone()).await?;
    assert_eq!(before.len(), 2);
    // Present and empty where nothing matched.
    let nothing = json!({"turns": [], "has_more": false});
    assert_eq!(before[0]["conversations"], nothing);
    assert_eq!(recalled_before["conversations"], nothing);

    // 240 turns, more than the ranked window of one search holds, each a
    // better match than any note.
    let mut said = Vec::new();
    for number in 0..240 {
        let mut one = turn(
            &format!("codex/{}", number / 8),
            &format!("harbour ferry timetable, harbour ferry timetable {number}"),
            Some(number),
        );
        one["idempotency_key"] = json!(format!("turn {number}"));
        said.push(one);
    }
    for batch in said.chunks(100) {
        env.call("core_record_utterance_batch", json!({"turns": batch}))
            .await?;
    }

    let after = paged(&env).await?;
    assert_eq!(memories(&after), memories(&before));
    let hybrid_after = env.call(SEARCH, hybrid).await?;
    assert_eq!(hybrid_after["memories"], hybrid_before["memories"]);
    let recalled = env.call(RECALL, question).await?;
    assert_eq!(recalled["sketches"], recalled_before["sketches"]);
    // Control: the turns do match, and better.
    let named = env
        .call(
            SEARCH,
            json!({"query": "harbour ferry timetable", "mode": "lexical", "schema_id": TURNS}),
        )
        .await?;
    assert!(
        named["memories"][0]["score"].as_f64() > after[0]["memories"][0]["score"].as_f64(),
        "{named}"
    );
    assert_eq!(named.get("conversations"), None, "{named}");

    let turns = &after[0]["conversations"];
    assert_eq!(apart(&after[0], "memory").len(), 4, "at most `limit`");
    assert_eq!(turns["has_more"], true);
    let hit = &turns["turns"][0];
    assert_eq!(hit["schema_id"], TURNS);
    assert_eq!(hit["turn"]["tool"], "codex", "{hit}");
    assert!(hit["turn"]["said_at"].is_string(), "{hit}");
    assert_eq!(hit.get("occurred_at"), None, "said once: {hit}");
    assert_eq!(hit.get("copies"), None, "{hit}");
    assert!(hit["body"].is_string(), "{hit}");
    assert_eq!(
        after[1].get("conversations"),
        None,
        "the first page had them"
    );
    let wide = env
        .call(
            SEARCH,
            json!({"query": "harbour ferry timetable", "mode": "lexical", "limit": 50}),
        )
        .await?;
    assert_eq!(apart(&wide, "memory").len(), 8);
    assert_eq!(apart(&recalled, "handle").len(), 12);
    assert_eq!(recalled["conversations"]["has_more"], true);

    // Requests whose own filters admit no turn answer none anywhere.
    for filter in [
        json!({"kind": "Abstraction"}),
        json!({"tags": ["harbour"]}),
        json!({"schema_id": "core/agent-note-v1"}),
        json!({"exclude_schema_ids": [TURNS]}),
    ] {
        let mut request = json!({"query": "harbour ferry timetable", "mode": "lexical"});
        for (name, value) in filter.as_object().ok_or("filter")? {
            request[name] = value.clone();
        }
        let page = env.call(SEARCH, request).await?;
        assert_eq!(page.get("conversations"), None, "{filter}");
        assert!(!page.to_string().contains(TURNS), "{filter}");
    }
    for cue in [
        json!({"query": "harbour ferry timetable", "kind": "Perspective"}),
        json!({"subjects": [hit["memory"]]}),
    ] {
        let packet = env.call(RECALL, cue).await?;
        assert_eq!(packet.get("conversations"), None, "{packet}");
    }
    env.shutdown().await;
    Ok(())
}

/// A listing stays the exhaustive read of a time window: it pages every turn
/// of a day among the memories, copies too.
#[tokio::test]
async fn a_listing_pages_every_turn_of_a_day() -> TestResult {
    let env = Env::new("proxiima_turns_listed").await?;
    let mut expected = Vec::new();
    for number in 0..40 {
        // Each message is stored twice, as a fork leaves it.
        let conversation = if number % 2 == 0 {
            "codex/a"
        } else {
            "codex/fork"
        };
        expected.push(
            say(
                &env,
                conversation,
                &format!("remark {}", number / 2),
                Some(5),
            )
            .await?,
        );
    }
    expected.push(env.remember("a note of another day").await?);
    let listing = json!({"order": "recency", "limit": 15});
    let mut listed = Vec::new();
    let mut cursor = Value::Null;
    loop {
        let mut request = listing.clone();
        request["cursor"] = cursor;
        let page = env.call(SEARCH, request).await?;
        assert_eq!(page.get("conversations"), None, "{page}");
        listed.extend(members(&page["memories"], "memory"));
        cursor = page["next_cursor"].clone();
        if cursor.is_null() {
            break;
        }
    }
    listed.reverse();
    assert_eq!(listed, expected);

    let day_only = env
        .call(
            SEARCH,
            json!({"order": "recency", "limit": 100, "time_basis": "observed",
                "since": day(5), "until": day(5), "schema_id": TURNS}),
        )
        .await?;
    assert_eq!(members(&day_only["memories"], "memory").len(), 40);
    env.shutdown().await;
    Ok(())
}

/// The turns of a search as (handle, the handles of its copies). It names the
/// conversation of each copy too.
fn messages(turns: &Value) -> Vec<(String, Vec<String>)> {
    handles_of(turns, "memory", |copy| {
        assert!(copy["conversation_id"].is_string(), "{copy}");
        &copy["memory"]
    })
}

/// The turns of a recall, which gives a copy by its handle alone.
fn recalled_messages(turns: &Value) -> Vec<(String, Vec<String>)> {
    handles_of(turns, "handle", |copy| copy)
}

fn handles_of(
    turns: &Value,
    handle: &str,
    copy: fn(&Value) -> &Value,
) -> Vec<(String, Vec<String>)> {
    let text = |value: &Value| value.as_str().expect("a handle").to_owned();
    turns
        .as_array()
        .expect("turns")
        .iter()
        .map(|turn| {
            let copies = turn.get("copies").map_or_else(Vec::new, |copies| {
                assert_ne!(copies, &json!([]), "absent when there are none");
                let copies = copies.as_array().expect("a list").iter();
                copies.map(copy).map(text).collect()
            });
            (text(&turn[handle]), copies)
        })
        .collect()
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one store: a fork, equal remarks and a crowd of copies
async fn a_message_stored_more_than_once_is_shown_once() -> TestResult {
    let env = Env::new("proxiima_turn_copies").await?;
    let find = |query: &'static str, limit: u32| {
        env.call(
            SEARCH,
            json!({"query": query, "mode": "lexical", "limit": limit}),
        )
    };
    let recall = |question: &'static str| env.call(RECALL, json!({"query": question}));

    // A fork copies a turn with its time into a conversation of its own.
    let original = say(&env, "codex/original", "Order the walnut shelf.", Some(1)).await?;
    let fork = say(&env, "codex/fork", "Order the walnut shelf.", Some(1)).await?;
    let one = [(original.clone(), vec![fork.clone()])];
    let found = find("walnut shelf", 8).await?;
    assert_eq!(messages(&found["conversations"]["turns"]), one);
    assert_eq!(found["conversations"]["has_more"], false);
    assert_eq!(
        found["conversations"]["turns"][0]["copies"],
        json!([{"memory": fork, "conversation_id": "codex/fork"}])
    );
    let recalled = recall("walnut shelf").await?;
    assert_eq!(recalled_messages(&recalled["conversations"]["turns"]), one);
    let named = env
        .call(
            SEARCH,
            json!({"query": "walnut shelf", "mode": "lexical", "schema_id": TURNS}),
        )
        .await?;
    assert_eq!(messages(&named["memories"]), one);

    // The same words are another remark at another time, by another speaker,
    // in another tool, and where a time or the tool is not known.
    for (conversation, speaker, said) in [
        ("codex/later", "user", Some(2)),
        ("codex/reply", "agent", Some(1)),
        ("grok/elsewhere", "user", Some(1)),
        ("codex/untimed", "user", None),
        ("codex/untimed-fork", "user", None),
        ("export-a", "user", Some(1)),
        ("export-b", "user", Some(1)),
    ] {
        let mut remark = turn(conversation, "Order the walnut shelf.", said);
        remark["speaker"] = json!(speaker);
        env.call(SAY, remark).await?;
    }
    let found = find("walnut shelf", 8).await?;
    let shown = messages(&found["conversations"]["turns"]);
    assert_eq!(shown.len(), 8, "{found}");
    assert_eq!(
        shown.iter().map(|(_, copies)| copies.len()).sum::<usize>(),
        1
    );

    // Three equal remarks at one instant, two of them in one conversation:
    // two are shown, whichever comes first, and three where the ID names no
    // listed tool.
    for (query, conversations, expected) in [
        ("marigold", ["codex/a", "codex/a", "codex/b"], 2),
        ("tulip", ["codex/b", "codex/a", "codex/a"], 2),
        ("crocus", ["codex/a", "codex/b", "codex/a"], 2),
        ("daffodil", ["export/a", "export/a", "export/b"], 3),
    ] {
        for conversation in conversations {
            say(&env, conversation, &format!("Yes, the {query}."), Some(3)).await?;
        }
        let found = find(query, 8).await?;
        let shown = messages(&found["conversations"]["turns"]);
        assert_eq!(shown.len(), expected, "{query}: {found}");
        let copies: usize = shown.iter().map(|(_, copies)| copies.len()).sum();
        assert_eq!(shown.len() + copies, 3, "{query}: {found}");
        for turn in found["conversations"]["turns"].as_array().ok_or("turns")? {
            for copy in turn["copies"].as_array().into_iter().flatten() {
                assert_ne!(
                    copy["conversation_id"], turn["turn"]["conversation_id"],
                    "{query}: {found}"
                );
            }
        }
    }

    // Four copies of the best match leave room for the next messages.
    let crowd = "Lantern order, lantern order: the lantern is brass.";
    let mut copies = Vec::new();
    for conversation in ["codex/one", "codex/two", "codex/three", "codex/four"] {
        copies.push(say(&env, conversation, crowd, Some(4)).await?);
    }
    let next = say(&env, "codex/one", "The lantern comes on Monday.", Some(5)).await?;
    let first = copies.remove(0);
    let two = [(first.clone(), copies.clone()), (next.clone(), Vec::new())];
    let found = find("lantern", 2).await?;
    assert_eq!(messages(&found["conversations"]["turns"]), two);
    // Where the copies fill the whole read, the list still says there is more,
    // and a page of the named schema goes on to the next message.
    let found = find("lantern", 1).await?;
    assert_eq!(messages(&found["conversations"]["turns"]), two[..1]);
    assert_eq!(found["conversations"]["has_more"], true);
    let mut page = json!({"query": "lantern", "mode": "lexical", "limit": 4, "schema_id": TURNS});
    let named = env.call(SEARCH, page.clone()).await?;
    assert_eq!(messages(&named["memories"]), two[..1]);
    assert_eq!(named["has_more"], true);
    page["cursor"] = named["next_cursor"].clone();
    let named = env.call(SEARCH, page).await?;
    assert_eq!(messages(&named["memories"]), two[1..]);

    // Newest first, the page's own boundary says where to go on.
    let older = say(&env, "codex/one", "The kettle is old.", Some(6)).await?;
    let mut kettles = Vec::new();
    for conversation in ["codex/one", "codex/two", "codex/three"] {
        kettles.push(say(&env, conversation, "The kettle is new.", Some(7)).await?);
    }
    let kettles = [(kettles.remove(0), kettles)];
    let mut page = json!({"query": "kettle", "mode": "lexical", "order": "recency",
        "time_basis": "observed", "limit": 3, "schema_id": TURNS});
    let named = env.call(SEARCH, page.clone()).await?;
    assert_eq!(messages(&named["memories"]), kettles);
    assert_eq!(named["has_more"], true);
    page["cursor"] = named["next_cursor"].clone();
    let named = env.call(SEARCH, page).await?;
    assert_eq!(messages(&named["memories"]), [(older, Vec::new())]);

    let recalled = recall("lantern").await?;
    // Newest first.
    assert_eq!(
        recalled_messages(&recalled["conversations"]["turns"]),
        [(next, Vec::new()), (first, copies)]
    );
    env.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn a_recall_shows_the_later_decision_first() -> TestResult {
    let env = Env::new("proxiima_turns_newest_first").await?;
    let earlier = say(
        &env,
        "claude-code/plan",
        "Paint the shed: paint the shed green, the shed paint is green.",
        Some(1),
    )
    .await?;
    let untimed = say(&env, "codex/loose", "Paint the shed some day.", None).await?;
    let later = say(
        &env,
        "codex/change",
        "We talked about it again last night, and the shed gets blue paint after all.",
        Some(9),
    )
    .await?;
    // Control: the earlier decision is the better match.
    let ranked = env
        .call(SEARCH, json!({"query": "shed paint", "mode": "lexical"}))
        .await?;
    assert_eq!(apart(&ranked, "memory")[0], earlier, "{ranked}");

    let recalled = env.call(RECALL, json!({"query": "shed paint"})).await?;
    assert_eq!(apart(&recalled, "handle"), [later, earlier, untimed]);
    let turns = &recalled["conversations"]["turns"];
    assert_eq!(turns[0]["space"], "current");
    assert_eq!(
        turns[0]["turn"],
        json!({"speaker": "user", "tool": "codex", "said_at": day(9)}),
        "a recall names no conversation"
    );
    assert_eq!(turns[2]["turn"]["said_at"], Value::Null);
    assert_eq!(recalled["conversations"]["has_more"], false);
    env.shutdown().await;
    Ok(())
}

/// The word that holds now often says less of the question than the talk it
/// replaces: a recall answers it beside the turns that match better, first.
#[tokio::test]
async fn a_recall_shows_a_later_decision_that_matches_less() -> TestResult {
    let env = Env::new("proxiima_turns_later_less").await?;
    let mut newest_first = Vec::new();
    for (turn, text) in [
        "which day is best for the harbour market stall",
        "the harbour market stall day could be friday",
        "friday is the day for the harbour market stall",
        "the harbour market stall has its day then",
        "print the harbour market stall day on the sign",
    ]
    .into_iter()
    .enumerate()
    {
        let said = say(&env, "codex/first", text, Some(i64::try_from(turn)?)).await?;
        newest_first.insert(0, said);
    }
    let later = say(
        &env,
        "claude-code/later",
        "make the stall saturday after all",
        Some(20),
    )
    .await?;

    // Control: the later decision is not among the three best matches.
    let question = "harbour market stall day";
    let best = env
        .call(RECALL, json!({"query": question, "limit": 3}))
        .await?;
    let shown = apart(&best, "handle");
    assert_eq!(shown.len(), 3, "{best}");
    assert!(!shown.contains(&later), "{best}");
    assert_eq!(best["conversations"]["has_more"], true, "{best}");

    let recalled = env.call(RECALL, json!({"query": question})).await?;
    newest_first.insert(0, later);
    assert_eq!(apart(&recalled, "handle"), newest_first, "{recalled}");
    assert_eq!(recalled["conversations"]["has_more"], false, "{recalled}");
    env.shutdown().await;
    Ok(())
}

/// The same question on fourteen days matches better each time than the one turn
/// that answers it. A recall shows the answer all the same, and repetitions in
/// the places that are left.
#[tokio::test]
async fn a_question_asked_again_leaves_a_recall_room_for_its_answer() -> TestResult {
    let env = Env::new("proxiima_turns_repeated").await?;
    let question = "how long is the change of trains";
    for day in 0..14 {
        say(&env, &format!("codex/day-{day}"), question, Some(day)).await?;
    }
    let answer = say(
        &env,
        "codex/ghent",
        "in ghent we have nine minutes for the change",
        Some(3),
    )
    .await?;

    // Control: a search lists the turns by their match, the answer not among them.
    let ranked = env
        .call(SEARCH, json!({"query": question, "mode": "lexical"}))
        .await?;
    let best = apart(&ranked, "memory");
    assert_eq!(best.len(), 8, "{ranked}");
    assert!(!best.contains(&answer), "{ranked}");

    let recalled = env.call(RECALL, json!({"query": question})).await?;
    let shown = apart(&recalled, "handle");
    assert_eq!(shown.len(), 12, "{recalled}");
    assert!(shown.contains(&answer), "{recalled}");
    assert_eq!(recalled["conversations"]["has_more"], true, "{recalled}");
    env.shutdown().await;
    Ok(())
}

/// Another person stores a better match under the same conversation ID, and
/// the reader's own message as a fork would. Neither shows anywhere.
#[tokio::test]
async fn another_persons_turns_stand_in_no_list_and_no_copies() -> TestResult {
    let env = Env::new("proxiima_turns_apart_persons").await?;
    let other = OwnerId::from(UserId::new(Uuid::now_v7()));
    let own = say(&env, "codex/shared", "The kiln fires at nine.", Some(1)).await?;
    let mut theirs = Vec::new();
    for (conversation, text) in [
        ("codex/shared", "Kiln, kiln fires, the kiln fires."),
        ("codex/shared", "The kiln fires at nine."),
        ("codex/their-fork", "The kiln fires at nine."),
    ] {
        let stored = env
            .call_as_with_role(other, Role::admin(), SAY, turn(conversation, text, Some(1)))
            .await?;
        theirs.push(handle_of(&stored)?);
    }
    let search = json!({"query": "kiln fires", "mode": "lexical"});
    let mut everywhere = search.clone();
    everywhere["all_spaces"] = json!(true);
    let mut named = search.clone();
    named["schema_id"] = json!(TURNS);
    let question = json!({"query": "kiln fires"});
    for (tool, request) in [
        (SEARCH, &search),
        (SEARCH, &everywhere),
        (SEARCH, &named),
        (RECALL, &question),
    ] {
        let answer = env.call(tool, request.clone()).await?;
        let rendered = answer.to_string();
        assert!(rendered.contains(&own), "{answer}");
        assert!(!rendered.contains("copies"), "{answer}");
        for hidden in &theirs {
            assert!(!rendered.contains(hidden), "{tool} {request}: {answer}");
        }
    }
    // Control: the person who said it finds it.
    let their_answer = env
        .call_as_with_role(other, Role::admin(), SEARCH, search.clone())
        .await?;
    assert_eq!(apart(&their_answer, "memory")[0], theirs[0]);

    let space = other.into_inner();
    let mut foreign = search;
    foreign["spaces"] = json!([space]);
    for (tool, request) in [
        (SEARCH, foreign),
        (RECALL, json!({"query": "kiln fires", "space": space})),
    ] {
        let refused = env.call(tool, request).await.expect_err(tool);
        assert!(
            refused.to_string().contains("unknown memory space"),
            "{refused}"
        );
    }
    env.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn a_groups_turns_stand_apart_for_its_members_only() -> TestResult {
    let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
    let writer = OwnerId::from(UserId::new(Uuid::now_v7()));
    let env = Env::in_owner("proxiima_turns_apart_group", group, writer).await?;
    let said = say(&env, "codex/team", "The anchor is repaired.", Some(1)).await?;
    let member = OwnerId::from(UserId::new(Uuid::now_v7()));
    let authz = env.stored_member(member, Role::viewer()).await?;
    let space = group.into_inner();
    let search = json!({"query": "anchor", "mode": "lexical", "all_spaces": true});
    let question = json!({"query": "anchor", "space": space});

    let found = env
        .call_as_member(member, &authz, SEARCH, search.clone())
        .await?;
    assert_eq!(apart(&found, "memory"), [said.as_str()]);
    assert_eq!(apart(&found, "space"), [space.to_string()]);
    let recalled = env
        .call_as_member(member, &authz, RECALL, question.clone())
        .await?;
    assert_eq!(apart(&recalled, "handle"), [said.as_str()]);
    assert_eq!(apart(&recalled, "space"), [space.to_string()]);

    // Without `space` the question reaches the group; `current` is the
    // member's own space alone.
    let anywhere = json!({"query": "anchor"});
    let own = json!({"query": "anchor", "space": "current"});
    let recalled = env
        .call_as_member(member, &authz, RECALL, anywhere.clone())
        .await?;
    assert_eq!(apart(&recalled, "handle"), [said.as_str()]);
    assert_eq!(apart(&recalled, "space"), [space.to_string()]);
    let recalled = env.call_as_member(member, &authz, RECALL, own).await?;
    assert_eq!(recalled["conversations"]["turns"], json!([]), "{recalled}");

    env.revoke(&authz).await?;
    let found = env.call_as(member, SEARCH, search).await?;
    assert_eq!(found["conversations"]["turns"], json!([]), "{found}");
    let found = env.call_as(member, RECALL, anywhere).await?;
    assert_eq!(found["conversations"]["turns"], json!([]), "{found}");
    assert!(env.call_as(member, RECALL, question).await.is_err());
    env.shutdown().await;
    Ok(())
}

/// A Goal shows one turn to a guest. That opens no search or recall of the
/// owner's turns, and the guest's own copy names none.
#[tokio::test]
async fn a_turn_a_goal_shows_to_a_guest_stands_in_none_of_their_lists() -> TestResult {
    let env = Env::new("proxiima_turns_apart_guest").await?;
    let words = "The orchard gate is locked.";
    let shown = say(&env, "codex/private", words, Some(1)).await?;
    let fact = env.remember("what the goal rests on").await?;
    let abstraction = env.derive("what follows", &fact).await?;
    let perspective = env.interpret("why it matters", &abstraction).await?;
    let goal = env
        .set_goal(&[&fact], &perspective, "a shared goal")
        .await?;
    let goal_handle = goal["goal_handle"].as_str().ok_or("goal handle")?;
    let guest = OwnerId::from(UserId::new(Uuid::now_v7()));
    env.call(
        "core_goal",
        json!({"action": "grant_access", "goal": goal_handle,
            "subject": guest.into_inner(), "read_ceiling": "Perspective",
            "write_ceiling": "None", "manage": false}),
    )
    .await?;
    env.call(
        "core_goal",
        json!({"action": "publish", "goal": goal_handle,
            "memory": shown, "permitted_use": "Read"}),
    )
    .await?;
    let own = env
        .call_as_with_role(
            guest,
            Role::admin(),
            SAY,
            turn("codex/guest", words, Some(1)),
        )
        .await?;
    let own = handle_of(&own)?;
    // Control: the guest reads the turn itself.
    env.read_as(guest, &format!("proxiima://memory/{shown}"))
        .await?;
    for (tool, request, field) in [
        (
            SEARCH,
            json!({"query": "orchard gate", "mode": "lexical", "all_spaces": true}),
            "memory",
        ),
        (RECALL, json!({"query": "orchard gate"}), "handle"),
    ] {
        let answer = env.call_as(guest, tool, request).await?;
        assert_eq!(apart(&answer, field), [own.as_str()], "{answer}");
        assert!(!answer.to_string().contains(&shown), "{answer}");
    }
    env.shutdown().await;
    Ok(())
}

/// A turn the person forgot and one the host erased go from every list and
/// from the copies, whether the message shown goes first or its copy.
#[tokio::test]
async fn a_turn_that_is_gone_stands_in_no_list_and_no_copies() -> TestResult {
    let env = Env::new("proxiima_turns_apart_gone").await?;
    for (word, erased, copy_first) in [
        ("tide", false, false),
        ("moon", false, true),
        ("gale", true, false),
        ("dune", true, true),
    ] {
        let words = format!("The {word} table is on the door.");
        let (original, fork) = (format!("codex/{word}"), format!("codex/{word}-fork"));
        let mut turns = [
            (say(&env, &original, &words, Some(1)).await?, original),
            (say(&env, &fork, &words, Some(1)).await?, fork),
        ];
        let both = vec![(turns[0].0.clone(), vec![turns[1].0.clone()])];
        if copy_first {
            turns.reverse();
        }
        let [first, last] = turns;
        let left = vec![(last.0.clone(), Vec::new())];
        for (gone, expected) in [(None, both), (Some(first), left), (Some(last), Vec::new())] {
            if let Some((memory, conversation)) = gone {
                if erased {
                    env.erase_conversation(&conversation).await?;
                } else {
                    env.call("core_forget", json!({"memory": memory})).await?;
                }
            }
            let found = env
                .call(SEARCH, json!({"query": word, "mode": "lexical"}))
                .await?;
            let recalled = env.call(RECALL, json!({"query": word})).await?;
            let shown = messages(&found["conversations"]["turns"]);
            assert_eq!(shown, expected, "{word}: {found}");
            let shown = recalled_messages(&recalled["conversations"]["turns"]);
            assert_eq!(shown, expected, "{word}: {recalled}");
        }
    }
    env.shutdown().await;
    Ok(())
}

/// A note keeps its links beside turns that more conclusions rest on than one
/// list of links holds, and a link of a copy belongs to the message shown.
#[tokio::test]
async fn the_links_of_notes_and_turns_have_their_own_places() -> TestResult {
    let env = Env::new("proxiima_turns_links").await?;
    let note = env.remember("copper kettle inventory").await?;
    env.derive("drawn from the note", &note).await?;
    let ask = json!({"query": "copper kettle", "mode": "lexical", "neighbor_edges": "structural"});
    let links = |answer: &Value, memory: &str| {
        members(&answer["neighbor_edges"], "target")
            .iter()
            .filter(|target| *target == memory)
            .count()
    };
    assert_eq!(links(&env.call(SEARCH, ask.clone()).await?, &note), 1);
    for number in 0..4 {
        let text = format!("copper kettle talk {number}");
        let said = say(&env, "codex/kettle", &text, Some(number)).await?;
        for conclusion in 0..52 {
            env.derive(&format!("conclusion {number} {conclusion}"), &said)
                .await?;
        }
    }
    let found = env.call(SEARCH, ask).await?;
    assert_eq!(apart(&found, "memory").len(), 4);
    assert_eq!(links(&found, &note), 1);

    let shown = say(&env, "codex/tin", "The tin lid is lost.", Some(1)).await?;
    let copy = say(&env, "codex/tin-fork", "The tin lid is lost.", Some(1)).await?;
    env.derive("drawn from the copy", &copy).await?;
    let found = env
        .call(
            SEARCH,
            json!({"query": "tin lid", "mode": "lexical", "neighbor_edges": "structural"}),
        )
        .await?;
    assert_eq!(
        messages(&found["conversations"]["turns"]),
        [(shown, vec![copy.clone()])]
    );
    assert_eq!(links(&found, &copy), 1, "{found}");
    env.shutdown().await;
    Ok(())
}
