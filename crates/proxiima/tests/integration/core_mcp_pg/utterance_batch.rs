//! A turn keeps its own identity across single writes, batches and retries.

use super::goal_evidence_kinds::{Env, handle_of};
use super::goal_prerequisites_audience::waiting_on;
use super::{
    AgentMemoryApp, CoreMcpErrorKind, GroupId, OwnerId, Proxiima, Relation, Role, UserId, Uuid,
    call_test_model_tool, clone_split_core_db, seed_group_membership,
    server_issued_group_space_selector, space_authz, storage, test_embedding,
};
use proxiima_core::error::ErrorCode;
use proxiima_core::{ConversationTool, SaidAt, UtteranceV1};
use proxiima_server::ToolInvocationError;
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const SINGLE: &str = "core_record_utterance";
const BATCH: &str = "core_record_utterance_batch";
const SEARCH: &str = "core_search_memories";

fn turn(key: &str, conversation: &str, text: &str) -> Value {
    json!({
        "idempotency_key": key, "conversation_id": conversation, "speaker": "user", "text": text
    })
}

#[tokio::test]
async fn repacking_mixed_conversations_replays_each_handle_in_request_order() -> TestResult {
    let env = Env::new("proxiima_turn_repack").await?;
    let question = turn("a1", "north", "Is the gate open?");
    let other = turn("b1", "south", "Is the dock empty?");
    let mut reply = turn("a2", "north", "The gate is open.");
    reply["speaker"] = json!("agent");

    let single = env.call(SINGLE, question.clone()).await?;
    let original = handle_of(&single)?;
    let batch = env
        .call(BATCH, json!({"turns":[other, question, reply]}))
        .await?;
    let results = batch["results"].as_array().ok_or("missing results")?;
    assert_eq!(results.len(), 3);
    let dock = handle_of(&results[0])?;
    let gate = handle_of(&results[2])?;
    assert_ne!(dock, gate);
    assert_ne!(dock, original);
    assert_ne!(gate, original);
    assert_eq!(results[0]["idempotent_replay"], false);
    assert_eq!(
        results[1],
        json!({"handle": original, "idempotent_replay": true})
    );
    assert_eq!(results[2]["idempotent_replay"], false);

    let retried = env.call(BATCH, json!({"turns":[reply, other]})).await?;
    let one = env.call(SINGLE, other).await?;
    assert_eq!(one, json!({"handle": dock, "idempotent_replay": true}));
    assert_eq!(
        retried["results"],
        json!([
            {"handle": gate, "idempotent_replay": true}, one
        ])
    );
    env.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn historical_search_keeps_the_first_observation_across_retries() -> TestResult {
    const EARLY: &str = "2021-03-02T11:00:00.123456Z";
    const LATE: &str = "2021-03-03T11:00:00Z";
    let env = Env::new("proxiima_turn_history").await?;
    let mut early = turn("first", "bridge", "The bridge is open.");
    early["observed_at"] = json!(EARLY);
    early["language"] = json!("english");
    let mut late = turn("second", "bridge", "The bridge is closed.");
    late["observed_at"] = json!(LATE);
    let batch = env.call(BATCH, json!({"turns":[late, early]})).await?;
    let handle = handle_of(&batch["results"][1])?;

    early["observed_at"] = json!(LATE);
    early["language"] = json!("de");
    let retry = env.call(BATCH, json!({"turns":[early]})).await?;
    assert_eq!(
        retry["results"],
        json!([{"handle": handle, "idempotent_replay": true}])
    );

    let mut window = json!({
        "schema_id":"core/utterance-v1", "order":"recency", "since":EARLY, "until":EARLY
    });
    let observed = env.call(SEARCH, window.clone()).await?;
    window["time_basis"] = json!("created");
    let created = env.call(SEARCH, window).await?;
    assert_eq!(created["memories"], json!([]));
    let hits = observed["memories"].as_array().ok_or("missing memories")?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["memory"], handle);
    assert_eq!(hits[0]["turn"]["said_at"], EARLY);
    assert_eq!(hits[0]["turn"]["speaker"], "user");
    assert_eq!(hits[0]["turn"]["conversation_id"], "bridge");
    env.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn a_forgotten_replay_stays_hidden_beside_a_fresh_turn() -> TestResult {
    let env = Env::new("proxiima_turn_forgotten").await?;
    let old = turn("old", "station", "Platform three");
    let fresh = turn("fresh", "station", "Platform four");
    let handle = handle_of(&env.call(SINGLE, old.clone()).await?)?;
    env.call("core_forget", json!({"memory":handle})).await?;

    let batch = env.call(BATCH, json!({"turns":[old, fresh]})).await?;
    let live = handle_of(&batch["results"][1])?;
    assert_ne!(live, handle);
    assert_eq!(
        batch["results"],
        json!([
            {"handle":handle, "idempotent_replay":true, "forgotten":true},
            {"handle":live, "idempotent_replay":false}
        ])
    );
    let page = env
        .call(
            SEARCH,
            json!({"order":"recency","schema_id":"core/utterance-v1"}),
        )
        .await?;
    let hits = page["memories"].as_array().ok_or("missing memories")?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["memory"], live);
    env.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn an_identical_turn_with_a_padded_duplicate_key_refuses_the_whole_batch() -> TestResult {
    let env = Env::new("proxiima_turn_duplicate").await?;
    let first = turn("repeat", "ferry", "Next departure?");
    let mut duplicate = first.clone();
    duplicate["idempotency_key"] = json!(" repeat\t");
    let err = env
        .call(BATCH, json!({"turns":[first, duplicate]}))
        .await
        .unwrap_err();
    assert_eq!(err.kind(), CoreMcpErrorKind::InvalidInput, "{err}");
    assert!(err.to_string().contains("turns[1]"), "{err}");
    assert_eq!(env.call(SINGLE, first).await?["idempotent_replay"], false);
    env.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn a_late_conflict_rolls_back_the_named_space_and_names_the_stored_turn() -> TestResult {
    let db = clone_split_core_db("proxiima_turn_conflict").await?;
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
    let built = Proxiima::<AgentMemoryApp>::app()
        .configure(|b| {
            b.database_url(db.runtime_url().to_owned())
                .store_number(0)
                .platform_database_url(db.platform_url().to_owned())
                .owner(owner)
                .served_surface(proxiima_core::ServedSurface::All)
        })
        .build()
        .await?;
    let tools = built.host().core_mcp_tools();
    seed_group_membership(&storage(&db).await?, &group, Relation::Admin, &owner).await;
    let authz = space_authz(owner, vec![owner, group], Role::admin());
    let shared = server_issued_group_space_selector(&tools, authz.clone(), owner).await;
    let call =
        |tool: &'static str, args| call_test_model_tool(&tools, authz.clone(), owner, tool, args);

    let first = turn("new", "signal", "Ready");
    let personal = handle_of(&call(SINGLE, first.clone()).await?)?;
    let second = turn("used", "signal", "Proceed");
    let mut seed = second.clone();
    seed["space"] = json!(shared);
    let existing = handle_of(&call(SINGLE, seed).await?)?;
    // The facade erases the version a conflict names, which a client needs to recover.
    let handler = tools.clone().into_dynamic_handler();
    let auth = proxiima::AuthContext {
        owner,
        authz: authz.clone(),
    };
    for (field, replacement) in [
        ("text", "Stop"),
        ("speaker", "agent"),
        ("conversation_id", "other"),
    ] {
        let mut changed = second.clone();
        changed[field] = json!(replacement);
        let err = handler
            .server
            .call_tool(
                BATCH,
                json!({"space":shared, "turns":[first, changed]}),
                proxiima_core::ToolCaller::new("test-model", "import", "1"),
                Some(auth.clone()),
            )
            .await
            .expect_err(field);
        let ToolInvocationError::Tool(err) = err else {
            panic!("{field}: {err:?}")
        };
        let conflict = err.version_conflict().ok_or("not a conflict")?;
        assert!(conflict.message.contains("turns[1]"), "{field}: {conflict}");
        assert_eq!(conflict.code, ErrorCode::IdempotencyConflict);
        assert_eq!(
            conflict.existing.map(|id| id.to_string()),
            Some(existing.clone())
        );
    }

    let page = call(
        SEARCH,
        json!({"order":"recency", "spaces":[shared], "schema_id":"core/utterance-v1"}),
    )
    .await?;
    let hits = page["memories"].as_array().ok_or("missing memories")?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["memory"], existing);

    let corrected = call(BATCH, json!({"space":shared, "turns":[first, second]})).await?;
    let admitted = handle_of(&corrected["results"][0])?;
    assert_ne!(admitted, personal);
    assert_eq!(
        corrected["results"],
        json!([
            {"handle":admitted, "idempotent_replay":false},
            {"handle":existing, "idempotent_replay":true}
        ])
    );
    assert_eq!(handle_of(&call(SINGLE, first).await?)?, personal);
    built.shutdown().await;
    Ok(())
}

/// `Proxiima.Memory.conversationTool` and `Proxiima.Memory.saidAt` over what
/// a real store keeps of a turn.
#[tokio::test]
async fn a_stored_turn_tells_its_tool_and_a_time_only_where_one_was_sent() -> TestResult {
    const SENT: &str = "2021-03-02T11:00:00.123456Z";
    let env = Env::new("proxiima_turn_origin").await?;
    let untimed = turn("untimed", "codex/7f3a", "The bridge is open.");
    let mut timed = turn("timed", "bridge", "The bridge is closed.");
    timed["observed_at"] = json!(SENT);
    let rfc3339 = &time::format_description::well_known::Rfc3339;
    let sent = time::OffsetDateTime::parse(SENT, rfc3339)?;

    for (stored, tool, said) in [
        (untimed, ConversationTool::Codex, SaidAt::Unknown),
        (timed, ConversationTool::Unknown, SaidAt::Known(sent)),
    ] {
        let handle = handle_of(&env.call(SINGLE, stored).await?)?;
        let read = env.read(&format!("proxiima://memory/{handle}")).await?;
        let turn: UtteranceV1 = serde_json::from_value(read["payload"].clone())?;
        let time = |field: &str| {
            time::OffsetDateTime::parse(read[field].as_str().unwrap_or_default(), rfc3339)
        };
        assert_eq!(turn.tool(), tool, "{read}");
        assert_eq!(
            SaidAt::of(time("occurred_at")?, time("created_at")?),
            said,
            "{read}"
        );
    }
    env.shutdown().await;
    Ok(())
}

/// Counts the statements sqlx sends while it is the thread's subscriber.
#[derive(Clone, Default)]
struct Statements(std::sync::Arc<std::sync::atomic::AtomicUsize>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Statements {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if event.metadata().target() == "sqlx::query" {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

#[tokio::test]
async fn a_longer_batch_sends_no_more_statements() -> TestResult {
    use tracing_subscriber::layer::SubscriberExt as _;
    let env = Env::embedding("proxiima_turn_statements", test_embedding()).await?;
    env.hold_embedding_jobs().await?;
    let batch = |tag: &str, turns: usize| {
        let turns: Vec<_> = (0..turns)
            .map(|n| turn(&format!("{tag}-{n}"), tag, &format!("Turn {n} of {tag}")))
            .collect();
        json!({"turns": turns})
    };
    env.call(BATCH, batch("warm", 1)).await?;
    let statements = Statements::default();
    let counting =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(statements.clone()));
    let mut sent = Vec::new();
    for (tag, turns) in [("short", 2), ("long", 60), ("short", 2), ("long", 60)] {
        let before = statements.0.load(std::sync::atomic::Ordering::Relaxed);
        env.call(BATCH, batch(tag, turns)).await?;
        sent.push(statements.0.load(std::sync::atomic::Ordering::Relaxed) - before);
    }
    drop(counting);
    let [short, long, short_again, long_again] = sent[..] else {
        panic!("four batches: {sent:?}")
    };
    assert!(short > 0, "the counter sees sqlx: {sent:?}");
    assert!(long <= short, "stored: {sent:?}");
    assert!(long_again <= short_again, "replayed: {sent:?}");
    let admin = env.admin().await?;
    let queued: i64 = sqlx::query_scalar("SELECT count(*) FROM proxiima_core.embedding_jobs")
        .fetch_one(&admin)
        .await?;
    admin.close().await;
    assert_eq!(queued, 1 + 2 + 60, "every stored turn waits for its vector");
    env.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn equal_turns_stay_apart_and_each_keeps_its_own_language() -> TestResult {
    let env = Env::new("proxiima_turn_equal").await?;
    let said = |key: &str, language: &str| {
        let mut said = turn(key, "gate", "Yes");
        said["language"] = json!(language);
        said
    };
    let stored = handle_of(&env.call(SINGLE, said("earlier", "english")).await?)?;
    let turns = [
        said("one", "english"),
        said("two", "german"),
        said("three", "french"),
    ];
    let batch = env.call(BATCH, json!({"turns": turns})).await?;
    let mut handles = vec![Uuid::parse_str(&stored)?];
    for result in batch["results"].as_array().ok_or("missing results")? {
        assert_eq!(result["idempotent_replay"], false);
        handles.push(Uuid::parse_str(&handle_of(result)?)?);
    }

    let admin = env.admin().await?;
    let rows: Vec<(String, String, String, Uuid)> = sqlx::query_as(
        "SELECT u.text, m.lexical_language::text, p.lexical_language::text, m.content_id
           FROM unnest($1::uuid[]) WITH ORDINALITY AS asked(t, n)
           JOIN proxiima_core.memory m USING (t)
           JOIN proxiima_core.utterance_v1 u USING (t)
           JOIN proxiima_core.projection p ON p.memory_id = asked.t
          ORDER BY asked.n",
    )
    .bind(&handles)
    .fetch_all(&admin)
    .await?;
    admin.close().await;
    let languages: Vec<_> = rows
        .iter()
        .map(|row| (row.1.as_str(), row.2.as_str()))
        .collect();
    assert_eq!(
        languages,
        [
            ("english", "english"),
            ("english", "english"),
            ("german", "german"),
            ("french", "french")
        ]
    );
    assert!(rows.iter().all(|row| row.0 == "Yes"));
    assert!(
        rows.iter().all(|row| row.3 == rows[0].3),
        "equal payloads share one content row: {rows:?}"
    );
    env.shutdown().await;
    Ok(())
}

/// A writer who reads Facts alone cannot see the content row of a turn it has
/// not stored yet, only the ones stored before.
#[tokio::test]
async fn an_ingest_writer_repeats_stored_words_beside_new_ones() -> TestResult {
    let person = || OwnerId::from(UserId::new(Uuid::now_v7()));
    let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
    let env = Env::in_owner("proxiima_turn_ingest_role", group, person()).await?;
    env.call(BATCH, json!({"turns": [turn("a", "words", "Yes.")]}))
        .await?;
    let writer = env.stored_member(person(), Role::ingest()).await?;
    let turns = json!({"turns": [turn("b", "words", "Yes."), turn("c", "words", "No.")]});
    let batch = env.call_as_member(group, &writer, BATCH, turns).await?;
    let stored = batch["results"].as_array().ok_or("missing results")?;
    assert_eq!(stored.len(), 2);
    for result in stored {
        assert_eq!(result["idempotent_replay"], false, "{result}");
    }
    env.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn two_imports_of_the_same_turns_at_once_store_each_turn_once() -> TestResult {
    let env = Env::new("proxiima_turn_race").await?;
    let turns: Vec<_> = (0..20)
        .map(|n| turn(&format!("k{n}"), "race", &format!("Turn {n}")))
        .collect();
    let mut reversed = turns.clone();
    reversed.reverse();
    let (forward, backward) = tokio::join!(
        env.call(BATCH, json!({"turns": turns})),
        env.call(BATCH, json!({"turns": reversed})),
    );
    let results = |batch: Value| -> Result<Vec<(String, bool)>, Box<dyn std::error::Error>> {
        batch["results"]
            .as_array()
            .ok_or("missing results")?
            .iter()
            .map(|result| Ok((handle_of(result)?, result["idempotent_replay"] == true)))
            .collect()
    };
    let (forward, mut backward) = (results(forward?)?, results(backward?)?);
    backward.reverse();
    for (one, other) in forward.iter().zip(&backward) {
        assert_eq!(one.0, other.0, "both answer the one stored turn");
        assert_ne!(one.1, other.1, "one of them stored it");
    }
    env.shutdown().await;
    Ok(())
}

/// An erase holds the owner's fence while a set waits for it: a turn the erase
/// took is stored again beside the new one, and both are admitted after it.
#[tokio::test]
async fn a_set_that_waited_for_an_erase_answers_what_the_erase_left() -> TestResult {
    let env = Env::new("proxiima_turn_erased").await?;
    let turns = |keys: &[&str]| {
        let turns: Vec<_> = keys.iter().map(|key| turn(key, "erase", key)).collect();
        json!({"turns": turns})
    };
    let kept = env.call(BATCH, turns(&["old"])).await?;
    let kept = Uuid::parse_str(&handle_of(&kept["results"][0])?)?;

    let admin = env.admin().await?;
    let mut erase = admin.begin().await?;
    let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(erase.as_mut())
        .await?;
    sqlx::query("SELECT proxiima_core.lock_owner_fences(ARRAY[$1::uuid], true)")
        .bind(env.owner.into_inner())
        .execute(erase.as_mut())
        .await?;
    let decide = async {
        waiting_on(&admin, holder).await?;
        // The ledger rows are what a repeated turn is found by.
        sqlx::query("DELETE FROM proxiima_core.ingest_keys WHERE t = $1")
            .bind(kept)
            .execute(erase.as_mut())
            .await?;
        let cutoff: time::OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(erase.as_mut())
            .await?;
        erase.commit().await?;
        Ok::<_, Box<dyn std::error::Error>>(cutoff)
    };
    let (batch, cutoff) = tokio::join!(env.call(BATCH, turns(&["new", "old"])), decide);
    let (batch, cutoff) = (batch?, cutoff?);
    let cutoff = cutoff - time::Duration::milliseconds(1);
    for result in batch["results"].as_array().ok_or("missing results")? {
        assert_eq!(result["idempotent_replay"], false, "{result}");
        let stored = proxiima_core::MemoryId::new(Uuid::parse_str(&handle_of(result)?)?);
        assert!(stored.created_at() >= cutoff, "admitted after the erase");
    }
    admin.close().await;
    env.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn every_turn_keeps_what_the_session_read_or_none_is_stored() -> TestResult {
    let env = Env::new("proxiima_turn_reads").await?;
    let read = env.remember("The gate opens at nine").await?;
    let reading = |memory: Uuid| {
        let pin = proxiima::ReadPin::Local {
            memory: proxiima_core::MemoryId::new(memory),
            space: env.owner,
        };
        env.member(env.owner, Role::admin())
            .with_read_set(proxiima::ReadSet::new([pin]).expect("one space per memory"))
            .expect("the read set binds")
    };
    let turns = json!({"turns": [turn("a", "gate", "When?"), turn("b", "gate", "At nine.")]});

    env.call_as_member(env.owner, &reading(Uuid::now_v7()), BATCH, turns.clone())
        .await
        .expect_err("a memory nobody can read refuses the write");
    let batch = env
        .call_as_member(env.owner, &reading(Uuid::parse_str(&read)?), BATCH, turns)
        .await?;
    let mut handles = Vec::new();
    for result in batch["results"].as_array().ok_or("missing results")? {
        assert_eq!(
            result["idempotent_replay"], false,
            "the refused call kept nothing"
        );
        handles.push(Uuid::parse_str(&handle_of(result)?)?);
    }
    let admin = env.admin().await?;
    let pinned: Vec<Vec<Uuid>> =
        sqlx::query_scalar("SELECT reads FROM proxiima_core.memory WHERE t = ANY($1)")
            .bind(&handles)
            .fetch_all(&admin)
            .await?;
    admin.close().await;
    assert_eq!(pinned, vec![vec![Uuid::parse_str(&read)?]; 2]);
    env.shutdown().await;
    Ok(())
}
