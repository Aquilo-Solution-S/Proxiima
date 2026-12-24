//! A turn keeps its own identity across single writes, batches and retries.

use super::goal_evidence_kinds::{Env, handle_of};
use super::{
    AgentMemoryApp, CoreMcpErrorKind, GroupId, OwnerId, Proxiima, Relation, Role, UserId, Uuid,
    call_test_model_tool, clone_split_core_db, seed_group_membership,
    server_issued_group_space_selector, space_authz, storage,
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
    let created = env.call(SEARCH, window.clone()).await?;
    assert_eq!(created["memories"], json!([]));
    window["time_basis"] = json!("observed");
    let observed = env.call(SEARCH, window).await?;
    let hits = observed["memories"].as_array().ok_or("missing memories")?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["memory"], handle);
    assert_eq!(hits[0]["occurred_at"], EARLY);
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
