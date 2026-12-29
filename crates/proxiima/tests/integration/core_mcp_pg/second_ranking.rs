//! A recall in the order of the host's second ranking.

use std::sync::{Arc, Mutex};

use proxiima::host::{RerankClient, RerankError, RerankScores};
use serde_json::{Value, json};

use super::clone_split_core_db;
use super::later_turns::Home;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// The question of a request and its texts.
type Asked = (String, Vec<String>);

/// Prefers the texts that hold `KEEPER`, and refuses while it is `away`.
#[derive(Debug, Default)]
struct Judge {
    away: Mutex<bool>,
    asked: Mutex<Vec<Asked>>,
}

const KEEPER: &str = "Detlef";

#[async_trait::async_trait]
impl RerankClient for Judge {
    async fn rerank(&self, question: &str, texts: &[String]) -> Result<RerankScores, RerankError> {
        let asked = (question.to_owned(), texts.to_vec());
        self.asked.lock().expect("asked").push(asked);
        if *self.away.lock().expect("away") {
            return Err(RerankError::Unreachable);
        }
        let score = |text: &String| f64::from(u8::from(text.contains(KEEPER)));
        RerankScores::of(texts.len(), texts.iter().map(score).enumerate())
    }
}

impl Judge {
    /// What was asked since the last time.
    fn asked(&self) -> Vec<Asked> {
        std::mem::take(&mut *self.asked.lock().expect("asked"))
    }
}

/// The best memory and Goal that match the question, and the best turn.
fn best(recalled: &Value) -> Vec<&str> {
    let sketches = recalled["sketches"].as_array().expect("sketches");
    let matching = |goals: bool| {
        let mut sketches = sketches.iter();
        sketches.find(|entry| (entry["kind"] == "Goal") == goals && entry["reason"] == "question")
    };
    // Newest first, and what was said later on the matter of the best one is newer.
    let turns = recalled["conversations"]["turns"].as_array();
    let entries = [
        matching(false),
        matching(true),
        turns.and_then(|turns| turns.last()),
    ];
    let entries = entries.into_iter().flatten();
    entries
        .filter_map(|entry| entry["sketch"].as_str())
        .collect()
}

/// Every sketch and turn a recall shows, in order.
fn shown(recalled: &Value) -> Vec<(&Value, &Value)> {
    let lists = [&recalled["sketches"], &recalled["conversations"]["turns"]];
    let entries = lists.into_iter().filter_map(Value::as_array).flatten();
    entries
        .map(|entry| (&entry["reason"], &entry["sketch"]))
        .collect()
}

fn far() -> String {
    format!("{KEEPER} minds it")
}

const TRIP: &str = "Plan the trip";

/// Notes, Goals and turns on the hut in winter. Of each the one that answers shares
/// the fewest words with the question.
async fn furnish(home: &Home) -> TestResult {
    let far = far();
    let goal = |title: &str, text: &str| {
        json!({"action": "set", "schema_id": "core/simple-text-v1", "title": title,
            "text": text})
    };
    home.call("core_remember", json!({"title": far, "body": "In winter"}))
        .await?;
    home.call("core_goal", goal(&far, "Before Friday")).await?;
    let near = [0, 1].map(|of| format!("Who minds our hut in winter, note {of}"));
    for title in &near {
        let note = json!({"title": title, "body": title});
        home.call("core_remember", note).await?;
        home.call("core_goal", goal(title, "Before Friday")).await?;
    }
    let packing = "Boots, ropes and lamps are packed on Thursday evening. ".repeat(12);
    let text = format!("{packing}The ferry to our hut in winter sails at six.");
    home.call("core_goal", goal(TRIP, &text)).await?;
    let mut said = vec![
        (2, "codex/far", "user", far.as_str()),
        (1, "codex/van", "user", "who has the van?"),
        (1, "codex/van", "agent", "Edda has it"),
        (1, "codex/van", "user", "good"),
    ];
    let near = near.iter();
    said.extend(near.map(|text| (1, "codex/near", "user", text.as_str())));
    home.say("current", &said).await
}

/// The one that answers stands behind the place a recall shows. The second ranking
/// reads it and brings it there: of the memories, the Goals and the turns, asked
/// once for all.
#[tokio::test]
async fn a_recall_stands_in_the_order_of_the_second_ranking() -> TestResult {
    let question = json!({"query": "who minds our hut in winter", "limit": 1,
        "other_words": "winter hut"});
    let database = clone_split_core_db("proxiima_second_ranking").await?;
    let judge = Arc::new(Judge::default());
    let client = judge.clone();
    let home = Home::boot_configured(database.name(), |host| host.reranker(client)).await?;
    furnish(&home).await?;

    let found = home.call("core_recall", question.clone()).await?;
    assert_eq!(best(&found), [far().as_str(); 3], "{found}");
    let asked = judge.asked();
    let [(asked, texts)] = asked.as_slice() else {
        panic!("one request: {asked:?}");
    };
    assert_eq!(asked, "who minds our hut in winter");
    // A title stands before the text, and a turn between what was said around it.
    for text in [
        format!("{} In winter", far()),
        format!("{}\nBefore Friday", far()),
        far(),
        "who has the van?\nEdda has it\ngood".to_owned(),
    ] {
        assert!(texts.contains(&text), "{text} in {texts:?}");
    }
    let mut trips = texts.iter().filter(|text| text.contains("The ferry"));
    let trip = trips.next().expect("the passage near to the question");
    assert!(trip.starts_with(&format!("{TRIP}\n")), "{trip}");

    // Without its scores a recall answers as in a home that has no second ranking.
    *judge.away.lock().expect("away") = true;
    let unranked = home.call("core_recall", question.clone()).await?;
    assert_eq!(judge.asked().len(), 1);
    let database = clone_split_core_db("proxiima_no_second_ranking").await?;
    let plain = Home::boot(database.name()).await?;
    furnish(&plain).await?;
    let expected = plain.call("core_recall", question).await?;
    assert_ne!(best(&expected), best(&found));
    assert_eq!(shown(&unranked), shown(&expected));
    assert_eq!(unranked["degraded_to_lexical"], false);
    home.fixture.shutdown().await;
    plain.fixture.shutdown().await;
    Ok(())
}

/// The second ranking has as much to choose from as the ledger says, of each
/// wording and of each list, also where the recall shows one of each. It gets no
/// more where each of two spaces of vectors finds as much.
#[tokio::test]
async fn the_second_ranking_reads_deep_in_every_list() -> TestResult {
    let read: usize = proxiima_core::ledger!(Proxiima.Search.rerankedRead);
    let database = clone_split_core_db("proxiima_second_ranking_depth").await?;
    let judge = Arc::new(Judge::default());
    let client = judge.clone();
    let home = Home::boot_configured(database.name(), |host| host.reranker(client)).await?;
    let wordings = ["beech planks", "oak boards"];
    let lists = ["noted", "wanted", "said"];
    for of in 0..read + 2 {
        for (words, space) in wordings
            .into_iter()
            .flat_map(|words| ["current", &home.fixture.shared_space].map(|space| (words, space)))
        {
            let [noted, wanted, said] = lists.map(|list| format!("{words} {list} {of} {space}"));
            let note = json!({"title": noted, "body": noted, "space": space});
            home.call("core_remember", note).await?;
            let goal = json!({"action": "set", "schema_id": "core/simple-text-v1",
                "title": wanted, "text": wanted, "space": space});
            home.call("core_goal", goal).await?;
            home.say(space, &[(1, &said, "user", &said)]).await?;
        }
    }
    for space in [json!("current"), Value::Null] {
        let question = json!({"query": wordings[0], "other_words": wordings[1], "limit": 1,
            "space": space});
        home.call("core_recall", question).await?;
        let asked = judge.asked();
        let [(_, texts)] = asked.as_slice() else {
            panic!("one request: {asked:?}");
        };
        for words in wordings {
            for list in lists {
                let of = format!("{words} {list} ");
                let texts = texts.iter().filter(|text| text.starts_with(&of));
                assert_eq!(texts.count(), read, "{of} in {space}");
            }
        }
        assert_eq!(texts.len(), wordings.len() * lists.len() * read);
    }
    home.fixture.shutdown().await;
    Ok(())
}
