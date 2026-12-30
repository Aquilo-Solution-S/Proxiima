//! The how-to's first step of a forget: a search for one word by recency lists
//! every version that has it, over as many pages as that takes.

use super::clone_split_core_db;
use super::later_turns::Home;
use serde_json::{Value, json};
use std::collections::BTreeSet;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn handle(answer: &Value) -> String {
    answer["handle"].as_str().expect("a handle").to_owned()
}

/// What a search for `word` lists in both spaces, page by page: the hits, and
/// the turns they name as copies.
async fn listed(
    home: &Home,
    word: &str,
    schema_id: Option<&str>,
) -> TestResult<(BTreeSet<String>, BTreeSet<String>)> {
    let mut search = json!({"query": word, "mode": "lexical", "order": "recency",
        "supersession": "all", "limit": 10,
        "spaces": ["current", home.fixture.shared.to_string()]});
    if let Some(schema_id) = schema_id {
        search["schema_id"] = json!(schema_id);
    }
    let (mut found, mut copies) = (BTreeSet::new(), BTreeSet::new());
    loop {
        let page = home.call("core_search_memories", search.clone()).await?;
        for hit in page["memories"].as_array().expect("memories") {
            let uri = hit["uri"].as_str().expect("a uri");
            let id = uri.rsplit('/').next().expect("an id");
            assert!(found.insert(id.to_owned()), "{id} is listed twice");
            for copy in hit["copies"].as_array().into_iter().flatten() {
                copies.insert(copy["memory"].as_str().expect("a copy").to_owned());
            }
        }
        match &page["next_cursor"] {
            Value::String(cursor) => search["cursor"] = json!(cursor),
            _ => return Ok((found, copies)),
        }
    }
}

/// `Will` is a filler word, which only a search for it alone looks for, and a
/// name stands in more than running text.
#[tokio::test]
async fn a_word_search_by_recency_lists_every_version_that_has_the_word() -> TestResult {
    let database = clone_split_core_db("proxiima_found_by_its_words").await?;
    let home = Home::boot(database.name()).await?;
    let note = async |note: Value| {
        let note = home.call("core_remember", note).await?;
        TestResult::Ok(handle(&note))
    };
    let mut bergkamp = BTreeSet::new();
    for body in [
        "Bergkamp's bill is open.",
        "Die Bergkamp-Akte liegt im Schrank.",
        "It is saved as bergkamp_contract.pdf.",
        "Send it to w.bergkamp@example.org.",
        "See https://example.org/people/w-bergkamp for the times.",
    ] {
        bergkamp.insert(note(json!({"title": "Attic", "body": body})).await?);
    }
    let titled = json!({"title": "Notes on Bergkamp", "body": "Pays on Fridays."});
    bergkamp.insert(note(titled).await?);
    let tagged = json!({"title": "Attic", "body": "Came twice.", "tags": ["bergkamp"]});
    bergkamp.insert(note(tagged).await?);
    let shared = home.fixture.shared.to_string();
    let shared = json!({"title": "Phone", "body": "Bergkamp: 0176 1.", "space": shared});
    bergkamp.insert(note(shared).await?);
    let before = note(json!({"title": "Attic key", "body": "Bergkamp has it."})).await?;
    note(
        json!({"title": "Attic key", "body": "It hangs in the office.",
        "supersedes": before, "idempotency_key": "after"}),
    )
    .await?;
    bergkamp.insert(before);
    for visit in 0..12 {
        let body = format!("Bergkamp came for visit {visit}.");
        bergkamp.insert(note(json!({"title": "Attic", "body": body})).await?);
    }
    let mut will = BTreeSet::new();
    for visit in 0..12 {
        let body = format!("Will came for visit {visit}.");
        will.insert(note(json!({"title": "Attic", "body": body})).await?);
    }
    note(json!({"title": "Cellar", "body": "Somebody else has the key."})).await?;

    let mut said = Vec::new();
    for (conversation, text) in [
        ("codex/one", "Bergkamp called."),
        ("codex/fork", "Bergkamp called."),
        ("codex/one", "Shall I write to Will?"),
        ("codex/one", "Yes, a friendly one."),
    ] {
        let turn = json!({"conversation_id": conversation, "speaker": "user", "text": text,
            "observed_at": "2026-03-01T09:00:00Z"});
        said.push(handle(&home.call("core_record_utterance", turn).await?));
    }

    let no_copies = BTreeSet::new();
    assert_eq!(
        listed(&home, "Bergkamp", None).await?,
        (bergkamp, no_copies.clone())
    );
    assert_eq!(listed(&home, "Will", None).await?, (will, no_copies));
    for (word, turns) in [("Bergkamp", &said[..2]), ("Will", &said[2..3])] {
        let (shown, copies) = listed(&home, word, Some("core/utterance-v1")).await?;
        let found: BTreeSet<_> = shown.union(&copies).cloned().collect();
        assert_eq!(found, turns.iter().cloned().collect(), "{word}");
    }
    home.fixture.shutdown().await;
    Ok(())
}
