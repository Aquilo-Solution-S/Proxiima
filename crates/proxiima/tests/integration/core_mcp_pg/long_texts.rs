//! A long text is found by any one matter in it, and shown where it stands.

use super::clone_split_core_db;
use super::later_turns::Home;
use serde_json::{Value, json};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const FERRY: &str = "The ferry to the island leaves from pier seven at noon.";

/// Many `matters`, each of its own words, with the ferry's in the last but four.
fn long_text(matters: usize) -> String {
    let matter = |of: usize| {
        let word = |at: usize| format!("m{of}w{at}");
        let words: Vec<_> = (0..30).map(word).collect();
        format!("Matter {of}: {}.", words.join(" "))
    };
    let ferry = matters - 5;
    let mut matters: Vec<_> = (0..matters).map(matter).collect();
    matters[ferry].push(' ');
    matters[ferry].push_str(FERRY);
    matters.join("\n")
}

/// The whole of a long text shares few of its words with any question, so among
/// short ones it was never found, and only its start was ever shown.
#[tokio::test]
async fn a_recall_shows_the_passage_of_a_long_text_that_matches() -> TestResult {
    let database = clone_split_core_db("proxiima_long_texts").await?;
    let home = Home::boot(database.name()).await?;
    let text = long_text(12);
    home.call("core_remember", json!({"title": "Minutes", "body": text}))
        .await?;
    let goal = json!({"action": "set", "schema_id": "core/simple-text-v1",
        "title": "Plan the trip", "text": text});
    home.call("core_goal", goal).await?;
    // A turn can be longer than what a search reads of a text.
    let said = long_text(70);
    assert!(said.find(FERRY) > Some(8_000));
    let turn = json!({"conversation_id": "codex/one", "speaker": "agent", "text": said,
        "observed_at": "2026-03-01T09:00:00Z"});
    home.call("core_record_utterance", turn).await?;
    for of in 0..12 {
        let body = format!("The island has a pier, number {of}.");
        home.call("core_remember", json!({"title": "Island", "body": body}))
            .await?;
    }
    let engine = home.fixture.built.host().engine();
    engine.drain_embedding_jobs(100).await?;

    let question = json!({"query": "from which pier does the ferry to the island leave at noon"});
    let found = home.call("core_recall", question.clone()).await?;
    let entry = |answer: &Value, sketch: &str| {
        let sketches = answer["sketches"].as_array().expect("sketches").iter();
        let mut named = sketches.filter(|entry| {
            let title = entry["sketch"].as_str().expect("a sketch");
            title.starts_with(sketch)
        });
        named.next().cloned().expect(sketch)
    };
    let passage = |shown: &Value| {
        let shown = shown.as_str().expect("a text").to_owned();
        assert!(shown.starts_with("… ") && shown.ends_with(" …"), "{shown}");
        assert!(shown.contains(FERRY), "{shown}");
        assert!(shown.chars().count() < 310, "{shown}");
    };
    assert_eq!(
        found["sketches"][0]["sketch"],
        entry(&found, "Minutes")["sketch"]
    );
    passage(&entry(&found, "Minutes")["text"]);
    passage(&entry(&found, "Plan the trip")["text"]);
    passage(&found["conversations"]["turns"][0]["sketch"]);
    let short = entry(&found, "Island");
    assert!(
        short["text"]
            .as_str()
            .is_some_and(|text| text.starts_with("The island"))
    );

    // Vectors an earlier server made say nothing of a place in the text.
    sqlx::query(
        "WITH stored AS (UPDATE proxiima_core.embeddings
                            SET embedding_version = embedding_version + 1)
         UPDATE proxiima_core.embedding_heads SET embedding_version = embedding_version + 1",
    )
    .execute(&home.fixture.admin_pool)
    .await?;
    let found = home.call("core_recall", question).await?;
    let start = entry(&found, "Minutes")["text"].clone();
    let start = start.as_str().ok_or("a text")?;
    assert!(
        start.starts_with("Matter 0:") && start.ends_with('…'),
        "{start}"
    );
    home.fixture.shutdown().await;
    Ok(())
}
