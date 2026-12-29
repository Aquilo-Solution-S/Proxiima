//! A recall asks its question in the caller's words and once more in others,
//! and shows what both find.

use super::goal_evidence_kinds::Env;
use serde_json::{Value, json};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const RECALL: &str = "core_recall";

fn titles(list: &Value, kept: impl Fn(&Value) -> bool) -> Vec<&str> {
    let list = list.as_array().expect("a list").iter();
    let shown = list.filter(|entry| kept(entry)).map(|entry| {
        let sketch = entry["sketch"].as_str().expect("a sketch");
        sketch.lines().next().unwrap_or_default()
    });
    shown.collect()
}

fn memories(recalled: &Value) -> Vec<&str> {
    titles(&recalled["sketches"], |entry| entry["kind"] != "Goal")
}

fn goals(recalled: &Value) -> Vec<&str> {
    titles(&recalled["sketches"], |entry| {
        entry["kind"] == "Goal" && entry["reason"] == "question"
    })
}

/// Newest first, whatever found them.
fn turns(recalled: &Value) -> Vec<&str> {
    titles(&recalled["conversations"]["turns"], |_| true)
}

/// By words alone, so that only a shared word finds anything. The memories, the
/// Goals and the turns of both wordings stand in turn, the query's first, and
/// share the places of one. What both find stands once.
#[tokio::test]
async fn a_recall_finds_what_either_wording_finds() -> TestResult {
    let env = Env::new("proxiima_other_words").await?;
    // Of equal matches the newer one comes first.
    for title in [
        "The electrician sends a bill",
        "The electrician comes on Monday",
        "Ask the sparky about the shed",
        "The electrician is called the sparky here",
    ] {
        let note = json!({"title": title, "body": title});
        env.call("core_remember", note).await?;
    }
    for title in [
        "Pay the electrician",
        "Ring the electrician",
        "Thank the sparky",
    ] {
        let goal = json!({"action": "set", "schema_id": "core/simple-text-v1", "title": title,
            "text": "Before Friday"});
        env.call("core_goal", goal).await?;
    }
    // The last one twice: a forked conversation keeps a copy.
    for (day, talk, text) in [
        (1, "codex/one", "the sparky wants cash"),
        (2, "codex/two", "is the electrician late"),
        (3, "codex/three", "the electrician has the key"),
        (4, "codex/four", "electrician and sparky are one person"),
        (4, "codex/five", "electrician and sparky are one person"),
    ] {
        let turn = json!({"conversation_id": talk, "speaker": "user", "text": text,
            "observed_at": format!("2026-01-0{day}T09:00:00Z")});
        env.call("core_record_utterance", turn).await?;
    }
    let recall =
        async |request: Value| -> TestResult<Value> { Ok(env.call(RECALL, request).await?) };

    let alone = recall(json!({"query": "electrician"})).await?;
    let own = [
        "The electrician is called the sparky here",
        "The electrician comes on Monday",
        "The electrician sends a bill",
    ];
    assert_eq!(memories(&alone), own);
    assert_eq!(
        goals(&alone),
        ["Ring the electrician", "Pay the electrician"]
    );

    let asked =
        |limit: u32| json!({"query": "electrician", "other_words": "sparky", "limit": limit});
    let found = recall(asked(8)).await?;
    let both = [own[0], own[1], "Ask the sparky about the shed", own[2]];
    assert_eq!(memories(&found), both);
    assert_eq!(
        goals(&found),
        [
            "Ring the electrician",
            "Thank the sparky",
            "Pay the electrician"
        ]
    );
    assert_eq!(
        turns(&found),
        [
            "electrician and sparky are one person",
            "the electrician has the key",
            "is the electrician late",
            "the sparky wants cash",
        ]
    );
    let copies = &found["conversations"]["turns"][0]["copies"];
    assert_eq!(copies.as_array().map(Vec::len), Some(1), "{copies}");

    // The second place is the other words' where theirs is not the same match.
    let few = recall(asked(3)).await?;
    assert_eq!(memories(&few), both[..3]);
    assert_eq!(turns(&few).len(), 3);
    assert!(turns(&few).contains(&"the sparky wants cash"), "{few}");

    // Whichever argument holds the question.
    let other = recall(json!({"other_words": "electrician"})).await?;
    assert_eq!(other, alone);
    let long = json!({"query": "electrician", "other_words": "word ".repeat(200)});
    let refused = env.call(RECALL, long).await.expect_err("too long");
    assert!(refused.to_string().contains("other_words"), "{refused}");
    env.shutdown().await;
    Ok(())
}
