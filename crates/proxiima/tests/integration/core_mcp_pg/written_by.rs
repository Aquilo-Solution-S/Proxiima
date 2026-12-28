//! An answer says which memories another member of a shared space wrote.

use std::collections::BTreeSet;

use super::decisions::{Shop, TestResult};
use serde_json::{Value, json};

type Ids = BTreeSet<String>;

/// The versions `answer` shows: those it says nothing of, and those another
/// member wrote.
fn shown(answer: &Value) -> (Ids, Ids) {
    let (mut unmarked, mut marked) = (Ids::new(), Ids::new());
    let mut rest = vec![answer];
    while let Some(value) = rest.pop() {
        match value {
            Value::Array(values) => rest.extend(values),
            Value::Object(fields) => {
                rest.extend(fields.values());
                let id = fields.get("handle").or_else(|| fields.get("memory"));
                if let Some(id) = id.and_then(Value::as_str) {
                    let of = match fields.get("written_by") {
                        None => &mut unmarked,
                        Some(said) => {
                            assert_eq!(said, "another member, not your user");
                            &mut marked
                        }
                    };
                    of.insert(id.to_owned());
                }
            }
            _ => {}
        }
    }
    (unmarked, marked)
}

fn ids<const N: usize>(ids: [&String; N]) -> Ids {
    ids.into_iter().cloned().collect()
}

/// Two members say and note the same in their group, and the person notes it in
/// their own space too.
#[tokio::test]
async fn every_read_marks_what_another_member_wrote() -> TestResult {
    let shop = Shop::new("proxiima_written_by").await?;
    let result: TestResult = async {
        let group = shop.group.into_inner().to_string();
        let handle = |stored: Value| stored["handle"].as_str().map(str::to_owned).ok_or("a handle");
        let turn = |who: &str| {
            json!({"conversation_id": format!("claude-code/{who}"), "speaker": "user",
                   "text": format!("My van is parked, {who}."), "idempotency_key": who,
                   "space": group})
        };
        let note = |who: &str, space: &str| {
            json!({"title": format!("Van, {who}"), "body": "My van is parked.", "space": space})
        };
        let (say, write) = ("core_record_utterance", "core_remember");
        let my_turn = handle(shop.call(say, turn("me")).await?)?;
        let my_note = handle(shop.call(write, note("me", &group)).await?)?;
        let at_home = handle(shop.call(write, note("at home", "current")).await?)?;
        let their_turn = handle(shop.colleague_calls(say, turn("them")).await?)?;
        let their_note = handle(shop.colleague_calls(write, note("them", &group)).await?)?;
        let mine = ids([&my_turn, &my_note, &at_home]);
        let theirs = ids([&their_turn, &their_note]);
        let every: Vec<_> = mine.union(&theirs).cloned().collect();

        let words = json!({"query": "van parked", "limit": 16});
        for (tool, args) in [
            ("core_recall", words.clone()),
            ("core_recall", json!({"subjects": every, "limit": 16})),
            (
                "core_search_memories",
                json!({"query": "van parked", "all_spaces": true}),
            ),
        ] {
            let answer = shop.call(tool, args.clone()).await?;
            assert_eq!(
                shown(&answer),
                (mine.clone(), theirs.clone()),
                "{tool} {args}"
            );
        }
        let conversation =
            |who: &str| format!("proxiima://conversation?id=claude-code/{who}&space={group}");
        for (uri, mine, theirs) in [
            (
                format!("proxiima://memories?ids={}", every.join(",")),
                mine.clone(),
                theirs.clone(),
            ),
            (
                format!("proxiima://memory/{my_note}"),
                ids([&my_note]),
                Ids::new(),
            ),
            (
                format!("proxiima://memory/{at_home}"),
                ids([&at_home]),
                Ids::new(),
            ),
            (
                format!("proxiima://memory/{their_note}"),
                Ids::new(),
                ids([&their_note]),
            ),
            (conversation("me"), ids([&my_turn]), Ids::new()),
            (conversation("them"), Ids::new(), ids([&their_turn])),
        ] {
            let answer = shop.env.read_as_member(shop.person, &shop.me, &uri).await?;
            assert_eq!(shown(&answer), (mine, theirs), "{uri}");
        }
        Ok(())
    }
    .await;
    shop.env.shutdown().await;
    result
}
