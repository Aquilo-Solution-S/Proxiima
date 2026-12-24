//! `proxiima://conversation`: one conversation's turns in the order they were
//! said, a page at a time, for those who may read its space.

use std::collections::HashMap;

use super::goal_evidence_kinds::{Env, handle_of};
use super::{CoreMcpError, CoreMcpErrorKind, GroupId, OwnerId, Role, UserId, Uuid};
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const SINGLE: &str = "core_record_utterance";
const BATCH: &str = "core_record_utterance_batch";

/// Every byte that is no ASCII letter or digit, percent-encoded.
fn encoded(raw: &str) -> String {
    raw.bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

fn said(minute: i64) -> String {
    (OffsetDateTime::UNIX_EPOCH + Duration::days(20_000) + Duration::minutes(minute))
        .format(&Rfc3339)
        .expect("RFC 3339")
}

fn turn(key: &str, conversation: &str, text: &str, minute: i64) -> Value {
    json!({
        "idempotency_key": key, "conversation_id": conversation, "speaker": "user",
        "text": text, "observed_at": said(minute),
    })
}

/// The env owner's own read of `uri`.
async fn read(env: &Env, uri: &str) -> Result<Value, CoreMcpError> {
    env.read_as_member(env.owner, &env.member(env.owner, Role::admin()), uri)
        .await
}

fn turns(page: &Value) -> &[Value] {
    page["turns"].as_array().expect("turns")
}

fn members(page: &Value, field: &str) -> Vec<String> {
    turns(page)
        .iter()
        .map(|turn| turn[field].as_str().expect(field).to_owned())
        .collect()
}

/// Every page of `uri` (which names a `limit`), following `next_cursor`.
async fn pages(env: &Env, uri: &str) -> TestResult<Vec<Value>> {
    let mut pages = vec![read(env, uri).await?];
    while let Some(cursor) = pages
        .last()
        .and_then(|page| page["next_cursor"].as_str())
        .map(str::to_owned)
    {
        assert!(pages.len() < 20, "the pages of {uri} do not end");
        pages.push(read(env, &format!("{uri}&cursor={cursor}")).await?);
    }
    Ok(pages)
}

/// Records `batch` and returns each text's handle.
async fn record(env: &Env, batch: &[Value]) -> TestResult<HashMap<String, String>> {
    let mut handles = HashMap::new();
    for chunk in batch.chunks(100) {
        let answered = env.call(BATCH, json!({ "turns": chunk })).await?;
        let results = answered["results"].as_array().ok_or("results")?;
        for (turn, result) in chunk.iter().zip(results) {
            handles.insert(
                turn["text"].as_str().ok_or("text")?.to_owned(),
                handle_of(result)?,
            );
        }
    }
    Ok(handles)
}

/// 120 turns, one remark of them in three parts that share its time, recorded
/// out of order between another conversation's turns.
#[tokio::test]
#[allow(clippy::too_many_lines)] // one corpus: paging, a start in the middle, cursors and refusals
async fn a_conversation_is_read_in_the_order_said() -> TestResult {
    const REMARKS: i64 = 118;
    let env = Env::new("proxiima_conversation_order").await?;
    let remark = |number: i64| -> Vec<String> {
        let parts = if number == 60 { 3 } else { 1 };
        (0..parts)
            .map(|part| format!("remark {number} part {part}"))
            .collect()
    };
    // 37 shares no factor with 118, so this visits every remark once.
    let mut batch = Vec::new();
    for number in (0..REMARKS).map(|step| (step * 37) % REMARKS) {
        for text in remark(number) {
            batch.push(turn(&text, "walk", &text, number));
        }
        if number % 20 == 0 {
            let text = format!("elsewhere {number}");
            batch.push(turn(&text, "other-walk", &text, number));
        }
    }
    let handles = record(&env, &batch).await?;
    let expected: Vec<String> = (0..REMARKS).flat_map(remark).collect();
    assert_eq!(expected.len(), 120);

    let read_all = pages(&env, "proxiima://conversation?id=walk&limit=50").await?;
    assert_eq!(
        read_all
            .iter()
            .map(|page| turns(page).len())
            .collect::<Vec<_>>(),
        [50, 50, 20]
    );
    assert_eq!(
        read_all
            .iter()
            .map(|page| page["has_more"] == true)
            .collect::<Vec<_>>(),
        [true, true, false]
    );
    assert_eq!(
        read_all
            .iter()
            .flat_map(|page| members(page, "text"))
            .collect::<Vec<_>>(),
        expected
    );
    let first = &read_all[0];
    assert_eq!(first["conversation_id"], "walk");
    assert_eq!(first["space"], "current");
    assert_eq!(first["tool"], Value::Null);
    assert_eq!(
        first["turns"][0]["turn"],
        json!({"speaker": "user", "conversation_id": "walk", "tool": null, "said_at": said(0)})
    );
    assert_eq!(first["turns"][0]["memory"], handles["remark 0 part 0"]);
    assert_eq!(first["turns"][0]["text_truncated"], false);

    // From the second part of the long remark, that turn included.
    let start = expected
        .iter()
        .position(|text| text == "remark 60 part 1")
        .ok_or("the part")?;
    let from = &handles["remark 60 part 1"];
    let rest = pages(
        &env,
        &format!("proxiima://conversation?from={from}&limit=25"),
    )
    .await?;
    assert_eq!(rest[0]["conversation_id"], "walk");
    assert_eq!(rest[0]["space"], "current");
    assert_eq!(
        rest.iter()
            .flat_map(|page| members(page, "text"))
            .collect::<Vec<_>>(),
        expected[start..]
    );
    // A cursor is a place in this conversation, whichever way in made it.
    let cursor = rest[0]["next_cursor"].as_str().ok_or("cursor")?;
    let by_id = read(
        &env,
        &format!("proxiima://conversation?id=walk&limit=25&cursor={cursor}"),
    )
    .await?;
    assert_eq!(members(&by_id, "text"), members(&rest[1], "text"));
    let foreign = read(
        &env,
        &format!("proxiima://conversation?id=other-walk&cursor={cursor}"),
    )
    .await
    .expect_err("a cursor of another conversation is refused");
    assert_eq!(foreign.kind(), CoreMcpErrorKind::InvalidInput);
    assert!(
        foreign.to_string().contains("cursor does not match"),
        "{foreign}"
    );

    let default = read(&env, "proxiima://conversation?id=walk").await?;
    assert_eq!(turns(&default).len(), 20);
    let clamped = read(&env, "proxiima://conversation?id=walk&limit=500").await?;
    assert_eq!(turns(&clamped).len(), 50);
    let unknown = read(&env, "proxiima://conversation?id=nobody-said-this").await?;
    assert_eq!(
        unknown,
        json!({"conversation_id": "nobody-said-this", "space": "current", "tool": null,
            "turns": [], "has_more": false, "next_cursor": null})
    );

    let note = env.remember("a note, not a turn").await?;
    for (query, says) in [
        ("id=walk&limit=0".to_owned(), "limit"),
        ("limit=5".to_owned(), "pass `id`"),
        ("id=".to_owned(), "must not be empty"),
        (format!("id=walk&from={from}"), "not both"),
        (format!("space=current&from={from}"), "leave `space` out"),
        (format!("from={note}"), "no conversation turn"),
    ] {
        let refused = read(&env, &format!("proxiima://conversation?{query}"))
            .await
            .expect_err(&query);
        assert_eq!(refused.kind(), CoreMcpErrorKind::InvalidInput, "{query}");
        assert!(refused.to_string().contains(says), "{query}: {refused}");
    }
    env.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn any_conversation_id_is_read_and_long_turns_are_cut() -> TestResult {
    let env = Env::new("proxiima_conversation_ids").await?;
    let awkward = "claude-code/a&b 100% ü/x";
    record(
        &env,
        &[
            turn("a", awkward, "first", 1),
            turn("b", awkward, "second", 2),
        ],
    )
    .await?;
    // Encoded throughout, and with only the two characters a query gives a
    // meaning of its own encoded.
    let plain = awkward.replace('%', "%25").replace('&', "%26");
    for id in [encoded(awkward), plain] {
        let page = read(&env, &format!("proxiima://conversation?id={id}")).await?;
        assert_eq!(page["conversation_id"], awkward, "{id}");
        assert_eq!(page["tool"], "claude-code", "{id}");
        assert_eq!(members(&page, "text"), ["first", "second"], "{id}");
    }
    for bad in ["100%", "100%2", "100%zz", "%C3", "a%00b"] {
        let refused = read(&env, &format!("proxiima://conversation?id={bad}"))
            .await
            .expect_err(bad);
        assert_eq!(refused.kind(), CoreMcpErrorKind::InvalidInput, "{bad}");
        assert!(refused.to_string().contains("percent-encoded"), "{refused}");
    }

    let long = format!("grok/{}", "x".repeat(100_000 - "grok/".len()));
    let cap = proxiima_core::MAX_TEXT_CAP_CHARS;
    let text = "y".repeat(cap + 1);
    let stored = env
        .call(
            SINGLE,
            json!({"conversation_id": long, "speaker": "agent", "text": text}),
        )
        .await?;
    let handle = handle_of(&stored)?;
    for uri in [
        format!("proxiima://conversation?id={long}"),
        format!("proxiima://conversation?from={handle}"),
    ] {
        let page = read(&env, &uri).await?;
        assert_eq!(page["conversation_id"], long);
        assert_eq!(page["tool"], "grok");
        assert_eq!(members(&page, "memory"), [handle.as_str()]);
        assert_eq!(page["turns"][0]["text"], "y".repeat(cap));
        assert_eq!(page["turns"][0]["text_truncated"], true);
        // Sent without a time: the time of storing is not a said time.
        assert_eq!(page["turns"][0]["turn"]["said_at"], Value::Null);
        assert!(page["turns"][0]["created_at"].is_string());
    }
    env.shutdown().await;
    Ok(())
}

/// What a caller can observe of a refused read, with the id it named replaced,
/// so a hidden turn and an absent one compare equal iff they are
/// indistinguishable.
fn observed(refused: &CoreMcpError, id: &str) -> String {
    format!("{refused:?}").replace(id, "<id>")
}

/// A well-formed local id that names nothing.
fn absent(existing: &str) -> TestResult<String> {
    let mut bytes = *existing.parse::<Uuid>()?.as_bytes();
    for byte in &mut bytes[12..] {
        *byte ^= 0xff;
    }
    Ok(Uuid::from_bytes(bytes).to_string())
}

#[tokio::test]
async fn another_persons_turns_under_the_same_id_stay_theirs() -> TestResult {
    let env = Env::new("proxiima_conversation_persons").await?;
    let other = OwnerId::from(UserId::new(Uuid::now_v7()));
    let own = record(&env, &[turn("own", "shared", "my own turn", 1)]).await?;
    let theirs = env
        .call_as_with_role(
            other,
            Role::admin(),
            SINGLE,
            json!({"conversation_id": "shared", "speaker": "user", "text": "their turn",
                "observed_at": said(2)}),
        )
        .await?;
    let theirs = handle_of(&theirs)?;

    let mine = read(&env, "proxiima://conversation?id=shared").await?;
    assert_eq!(members(&mine, "memory"), [own["my own turn"].as_str()]);
    let their_read = env
        .read_as(other, "proxiima://conversation?id=shared")
        .await?;
    assert_eq!(members(&their_read, "memory"), [theirs.as_str()]);

    let named = read(
        &env,
        &format!(
            "proxiima://conversation?id=shared&space={}",
            other.into_inner()
        ),
    )
    .await
    .expect_err("another person's space is refused");
    assert_eq!(named.kind(), CoreMcpErrorKind::InvalidInput);
    assert!(
        named.to_string().contains("unknown memory space"),
        "{named}"
    );

    let nothing = absent(&theirs)?;
    let hidden = read(&env, &format!("proxiima://conversation?from={theirs}"))
        .await
        .expect_err("another person's turn is refused");
    let unknown = read(&env, &format!("proxiima://conversation?from={nothing}"))
        .await
        .expect_err("an unknown turn is refused");
    assert_eq!(observed(&hidden, &theirs), observed(&unknown, &nothing));
    env.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn a_group_conversation_is_read_by_its_members_only() -> TestResult {
    let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
    let writer = OwnerId::from(UserId::new(Uuid::now_v7()));
    let env = Env::in_owner("proxiima_conversation_group", group, writer).await?;
    let said_here = record(
        &env,
        &[turn("one", "team", "one", 1), turn("two", "team", "two", 2)],
    )
    .await?;
    let by_id = format!(
        "proxiima://conversation?id=team&space={}&limit=1",
        group.into_inner()
    );
    let from = format!("proxiima://conversation?from={}", said_here["one"]);

    let member = OwnerId::from(UserId::new(Uuid::now_v7()));
    let authz = env.stored_member(member, Role::viewer()).await?;
    let first = env.read_as_member(member, &authz, &by_id).await?;
    assert_eq!(members(&first, "text"), ["one"]);
    assert_eq!(first["space"], group.into_inner().to_string());
    let started = env.read_as_member(member, &authz, &from).await?;
    assert_eq!(members(&started, "text"), ["one", "two"]);
    let cursor = first["next_cursor"].as_str().ok_or("cursor")?;

    let outsider = OwnerId::from(UserId::new(Uuid::now_v7()));
    // The member once removed has the next session of someone outside.
    env.revoke(&authz).await?;
    for (reader, uri) in [
        (outsider, by_id.clone()),
        (member, by_id.clone()),
        (member, format!("{by_id}&cursor={cursor}")),
    ] {
        let refused = env.read_as(reader, &uri).await.expect_err(&uri);
        assert_eq!(refused.kind(), CoreMcpErrorKind::InvalidInput, "{uri}");
        assert!(
            refused.to_string().contains("unknown memory space"),
            "{refused}"
        );
    }
    let refused = env
        .read_as(outsider, &from)
        .await
        .expect_err("an outsider cannot start at a turn");
    assert!(refused.to_string().contains("not found"), "{refused}");
    env.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn a_transferred_turn_is_read_where_it_went() -> TestResult {
    let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
    let person = OwnerId::from(UserId::new(Uuid::now_v7()));
    let env = Env::in_owner("proxiima_conversation_transfer", group, person).await?;
    let authz = env.stored_member(person, Role::admin()).await?;
    let mut handles = Vec::new();
    for (text, minute) in [("stays", 1), ("moves", 2)] {
        let stored = env
            .call_as_member(
                person,
                &authz,
                SINGLE,
                json!({"space": "current", "conversation_id": "moving", "speaker": "user",
                    "text": text, "observed_at": said(minute)}),
            )
            .await?;
        handles.push(handle_of(&stored)?);
    }
    env.call_as_member(
        person,
        &authz,
        "core_transfer",
        json!({"action": "transfer_to_owner", "entity": handles[1],
            "to_owner": group.into_inner()}),
    )
    .await?;

    let own = env
        .read_as_member(person, &authz, "proxiima://conversation?id=moving")
        .await?;
    assert_eq!(members(&own, "text"), ["stays"]);
    let in_group = format!(
        "proxiima://conversation?id=moving&space={}",
        group.into_inner()
    );
    let member = OwnerId::from(UserId::new(Uuid::now_v7()));
    let viewer = env.stored_member(member, Role::viewer()).await?;
    let moved = env.read_as_member(member, &viewer, &in_group).await?;
    assert_eq!(members(&moved, "text"), ["moves"]);
    let from = format!("proxiima://conversation?from={}", handles[1]);
    let started = env.read_as_member(member, &viewer, &from).await?;
    assert_eq!(members(&started, "text"), ["moves"]);
    let outsider = OwnerId::from(UserId::new(Uuid::now_v7()));
    for uri in [in_group, from] {
        assert!(env.read_as(outsider, &uri).await.is_err(), "{uri}");
    }
    env.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn a_turn_a_goal_shows_to_a_guest_does_not_open_its_conversation() -> TestResult {
    let env = Env::new("proxiima_conversation_guest").await?;
    let handles = record(
        &env,
        &[
            turn("shown", "private", "shown", 1),
            turn("kept", "private", "kept", 2),
        ],
    )
    .await?;
    let shown = &handles["shown"];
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
        json!({"action": "grant_access", "goal_handle": goal_handle,
            "subject": guest.into_inner(), "read_ceiling": "Perspective",
            "write_ceiling": "None", "manage": false}),
    )
    .await?;
    env.call(
        "core_goal",
        json!({"action": "publish", "goal_handle": goal_handle,
            "memory_id": shown, "permitted_use": "Read"}),
    )
    .await?;

    // Control: the guest reads the turn itself, with its `turn`.
    let one = env
        .read_as(guest, &format!("proxiima://memory/{shown}"))
        .await?;
    assert_eq!(one["turn"]["conversation_id"], "private", "{one}");

    let nothing = absent(shown)?;
    let from = env
        .read_as(guest, &format!("proxiima://conversation?from={shown}"))
        .await
        .expect_err("a shown turn does not open its conversation");
    let unknown = env
        .read_as(guest, &format!("proxiima://conversation?from={nothing}"))
        .await
        .expect_err("an unknown turn is refused");
    assert_eq!(observed(&from, shown), observed(&unknown, &nothing));
    let space = env
        .read_as(
            guest,
            &format!(
                "proxiima://conversation?id=private&space={}",
                env.owner.into_inner()
            ),
        )
        .await
        .expect_err("the owner's space stays closed");
    assert!(
        space.to_string().contains("unknown memory space"),
        "{space}"
    );
    let own = env
        .read_as(guest, "proxiima://conversation?id=private")
        .await?;
    assert_eq!(own["turns"], json!([]));
    env.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn a_forgotten_turn_is_absent_from_its_conversation() -> TestResult {
    let env = Env::new("proxiima_conversation_forgotten").await?;
    let handles = record(
        &env,
        &[
            turn("a", "gone", "a", 1),
            turn("b", "gone", "b", 2),
            turn("c", "gone", "c", 3),
        ],
    )
    .await?;
    env.call("core_forget", json!({"memory": handles["b"]}))
        .await?;
    let page = read(&env, "proxiima://conversation?id=gone").await?;
    assert_eq!(members(&page, "text"), ["a", "c"]);
    let nothing = absent(&handles["b"])?;
    let forgotten = read(
        &env,
        &format!("proxiima://conversation?from={}", handles["b"]),
    )
    .await
    .expect_err("a forgotten turn is no start");
    let unknown = read(&env, &format!("proxiima://conversation?from={nothing}"))
        .await
        .expect_err("an unknown turn is refused");
    assert_eq!(
        observed(&forgotten, &handles["b"]),
        observed(&unknown, &nothing)
    );
    env.shutdown().await;
    Ok(())
}

/// One reader, two spaces they may read, one conversation id in both: a cursor
/// stays with the space it was made in.
#[tokio::test]
async fn a_cursor_goes_on_only_in_the_space_it_was_made_in() -> TestResult {
    let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
    let writer = OwnerId::from(UserId::new(Uuid::now_v7()));
    let env = Env::in_owner("proxiima_conversation_cursor", group, writer).await?;
    record(
        &env,
        &[turn("g1", "same", "g1", 1), turn("g2", "same", "g2", 2)],
    )
    .await?;
    let reader = OwnerId::from(UserId::new(Uuid::now_v7()));
    let authz = env.stored_member(reader, Role::viewer()).await?;
    for own in [turn("o1", "same", "o1", 1), turn("o2", "same", "o2", 2)] {
        env.call_as_with_role(reader, Role::admin(), SINGLE, own)
            .await?;
    }

    let own_uri = "proxiima://conversation?id=same&limit=1";
    let first = env.read_as_member(reader, &authz, own_uri).await?;
    assert_eq!(members(&first, "text"), ["o1"]);
    let cursor = first["next_cursor"].as_str().ok_or("cursor")?;
    // Control: the cursor goes on where it was made.
    let next = env
        .read_as_member(reader, &authz, &format!("{own_uri}&cursor={cursor}"))
        .await?;
    assert_eq!(members(&next, "text"), ["o2"]);

    let in_group = format!(
        "proxiima://conversation?id=same&limit=1&space={}",
        group.into_inner()
    );
    let group_first = env.read_as_member(reader, &authz, &in_group).await?;
    assert_eq!(members(&group_first, "text"), ["g1"]);
    let refused = env
        .read_as_member(reader, &authz, &format!("{in_group}&cursor={cursor}"))
        .await
        .expect_err("another space's cursor is refused");
    assert_eq!(refused.kind(), CoreMcpErrorKind::InvalidInput, "{refused}");
    assert!(refused.to_string().contains("cursor"), "{refused}");
    env.shutdown().await;
    Ok(())
}

/// Every row of `Proxiima.Query.conversationAdmitted`, read through the
/// resource: who reads decides whether the space is readable, and which turn
/// they name whether the turn is.
#[tokio::test]
async fn a_conversation_read_is_admitted_as_the_ledger_vectors_say() -> TestResult {
    #[derive(serde::Deserialize)]
    struct Row {
        #[serde(rename = "in")]
        input: (String, bool, bool),
        out: bool,
    }
    let vectors: Value =
        serde_json::from_str(include_str!("../../../../core/tests/ledger_vectors.json"))?;
    let rows: Vec<Row> =
        serde_json::from_value(vectors["Proxiima.Query.conversationAdmitted"].clone())?;
    assert_eq!(rows.len(), 8);

    let env = Env::new("proxiima_conversation_admitted").await?;
    let handles = record(
        &env,
        &[
            turn("shown", "private", "shown", 1),
            turn("kept", "private", "kept", 2),
            turn("gone", "private", "gone", 3),
        ],
    )
    .await?;
    env.call("core_forget", json!({"memory": handles["gone"]}))
        .await?;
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
        json!({"action": "grant_access", "goal_handle": goal_handle,
            "subject": guest.into_inner(), "read_ceiling": "Perspective",
            "write_ceiling": "None", "manage": false}),
    )
    .await?;
    env.call(
        "core_goal",
        json!({"action": "publish", "goal_handle": goal_handle,
            "memory_id": handles["shown"], "permitted_use": "Read"}),
    )
    .await?;

    for row in rows {
        let (start, owner_readable, turn_readable) = row.input;
        let named = match (owner_readable, turn_readable) {
            (true, true) | (false, false) => &handles["kept"],
            (true, false) => &handles["gone"],
            (false, true) => &handles["shown"],
        };
        let uri = match start.as_str() {
            "turn" => format!("proxiima://conversation?from={named}"),
            "beginning" => format!(
                "proxiima://conversation?id=private&space={}",
                env.owner.into_inner()
            ),
            other => return Err(format!("unknown start {other}").into()),
        };
        let answered = if owner_readable {
            read(&env, &uri).await
        } else {
            env.read_as(guest, &uri).await
        };
        assert_eq!(
            answered.is_ok(),
            row.out,
            "({start}, {owner_readable}, {turn_readable}): {answered:?}"
        );
    }
    env.shutdown().await;
    Ok(())
}
