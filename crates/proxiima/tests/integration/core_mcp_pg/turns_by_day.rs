//! A question about a time reads conversation turns by when they were said,
//! and a found turn carries the first line of the turn after it.

use super::goal_evidence_kinds::{Env, handle_of};
use super::{GroupId, OwnerId, PgStorage, Role, UserId, Uuid};
use proxiima_core::storage_ports::MemoryReadPort as _;
use proxiima_storage_pg::{PgPlatformScope, PgPoolConfig, PgTuning};
use serde_json::{Value, json};
use std::cell::Cell;
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const SEARCH: &str = "core_search_memories";
const RECALL: &str = "core_recall";
const SAY: &str = "core_record_utterance";
const TURNS: &str = "core/utterance-v1";

/// `days` from now: the store's own times are now.
fn from_now(days: i64) -> String {
    (OffsetDateTime::now_utc() + Duration::days(days))
        .format(&Rfc3339)
        .expect("RFC 3339")
}

fn turn(conversation: &str, speaker: &str, text: &str, said: Option<i64>) -> Value {
    let mut turn = json!({"conversation_id": conversation, "speaker": speaker, "text": text});
    if let Some(said) = said {
        turn["observed_at"] = json!(from_now(said));
    }
    turn
}

async fn say(
    env: &Env,
    conversation: &str,
    speaker: &str,
    text: &str,
    said: Option<i64>,
) -> TestResult<String> {
    handle_of(
        &env.call(SAY, turn(conversation, speaker, text, said))
            .await?,
    )
}

fn with(mut request: Value, more: &Value) -> Value {
    for (name, value) in more.as_object().expect("an object") {
        request[name] = value.clone();
    }
    request
}

fn handles(list: &Value) -> Vec<String> {
    list.as_array()
        .expect("a list")
        .iter()
        .map(|row| {
            let handle = row.get("handle").unwrap_or(&row["memory"]);
            handle.as_str().expect("a handle").to_owned()
        })
        .collect()
}

/// Every hit of `request`, page by page.
async fn paged(env: &Env, mut request: Value) -> TestResult<Vec<String>> {
    let mut hits = Vec::new();
    // Bounded, so that a cursor that stands still fails instead of spinning.
    for _ in 0..16 {
        let found = env.call(SEARCH, request.clone()).await?;
        hits.extend(handles(&found["memories"]));
        if found["next_cursor"].is_null() {
            return Ok(hits);
        }
        request["cursor"] = found["next_cursor"].clone();
    }
    Err(format!("the pages do not end: {hits:?}").into())
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one corpus, asked for each window and order
async fn a_window_reads_turns_by_the_day_said() -> TestResult {
    let env = Env::new("proxiima_turns_by_day").await?;
    // Stored today, the newer remark first.
    let yesterday = say(&env, "codex/a", "user", "ferry at noon", Some(-1)).await?;
    let last_week = say(&env, "codex/b", "user", "ferry at nine", Some(-7)).await?;
    let undated = say(&env, "codex/c", "user", "ferry at dusk", None).await?;
    let note = env.remember("ferry timetable").await?;

    let search = json!({"query": "ferry", "mode": "lexical"});
    let named = with(search.clone(), &json!({"schema_id": TURNS}));
    let week = json!({"since": from_now(-10), "until": from_now(-4)});
    let since_yesterday = json!({"since": from_now(-2), "until": from_now(1)});
    for asked in [json!({}), json!({"time_basis": "observed"})] {
        let asked_week = with(week.clone(), &asked);
        let found = env.call(SEARCH, with(search.clone(), &asked_week)).await?;
        assert_eq!(
            handles(&found["conversations"]["turns"]),
            [last_week.as_str()],
            "{asked}: {found}"
        );
        assert_eq!(handles(&found["memories"]), [""; 0], "{asked}: {found}");
        let found = env.call(SEARCH, with(named.clone(), &asked_week)).await?;
        assert_eq!(handles(&found["memories"]), [last_week.as_str()], "{asked}");

        // Said yesterday, so inside; the others were only stored today.
        let asked_recent = with(since_yesterday.clone(), &asked);
        let found = env
            .call(SEARCH, with(search.clone(), &asked_recent))
            .await?;
        assert_eq!(
            handles(&found["conversations"]["turns"]),
            [yesterday.as_str()],
            "{asked}: {found}"
        );
        assert_eq!(handles(&found["memories"]), [note.as_str()], "{asked}");
    }

    // Asked for the day each was stored, the search holds them all today.
    let stored = json!({"time_basis": "created"});
    let asked = with(with(search.clone(), &week), &stored);
    let found = env.call(SEARCH, asked).await?;
    assert_eq!(
        handles(&found["conversations"]["turns"]),
        [""; 0],
        "{found}"
    );
    let asked = with(with(search.clone(), &since_yesterday), &stored);
    let found = env.call(SEARCH, asked).await?;
    assert_eq!(
        handles(&found["conversations"]["turns"]).len(),
        3,
        "{found}"
    );

    // Without a window the turn without a time is found too.
    let found = env.call(SEARCH, search.clone()).await?;
    let mut all = handles(&found["conversations"]["turns"]);
    all.sort();
    let mut expected = [yesterday.clone(), last_week.clone(), undated.clone()];
    expected.sort();
    assert_eq!(all, expected, "{found}");

    // Newest first is by the time said; the turn without one comes last.
    let newest = [yesterday.as_str(), last_week.as_str(), undated.as_str()];
    let recency = json!({"order": "recency"});
    let found = env.call(SEARCH, with(search.clone(), &recency)).await?;
    assert_eq!(handles(&found["conversations"]["turns"]), newest, "{found}");

    // Pages of the named search go on in the same order, past the dated turns
    // and from one undated turn to the next.
    let undated_too = say(&env, "codex/d", "user", "ferry at dawn", None).await?;
    let page = with(named.clone(), &json!({"order": "recency", "limit": 1}));
    assert_eq!(
        paged(&env, page).await?,
        [&yesterday, &last_week, &undated_too, &undated].map(String::as_str)
    );
    let windowed = json!({"order": "recency", "limit": 1, "since": from_now(-10)});
    assert_eq!(
        paged(&env, with(named.clone(), &windowed)).await?,
        [yesterday.as_str(), last_week.as_str()]
    );

    // A bound finer than a parsed time is refused rather than cut.
    for asked in [
        json!({"since": "2020-01-01T00:00:00.0000000001Z"}),
        json!({"until": "2020-01-01.00:00:00.0000000001Z"}),
    ] {
        for clock in [&json!({}), &stored] {
            let asked = with(with(search.clone(), &asked), clock);
            let refused = env.call(SEARCH, asked.clone()).await;
            let why = refused.expect_err("an over-long fraction").to_string();
            assert!(why.contains("at most nine fractional"), "{asked}: {why}");
        }
    }

    // A listing puts a turn sent without a time on the day it was stored, and
    // lists by the storing alone where that is asked for.
    let listing = json!({"order": "recency", "schema_id": TURNS});
    let listed = env.call(SEARCH, listing.clone()).await?;
    assert_eq!(
        handles(&listed["memories"]),
        [&undated_too, &undated, &yesterday, &last_week].map(String::as_str),
        "{listed}"
    );
    let since = with(listing, &json!({"since": from_now(-1)}));
    let listed = env.call(SEARCH, with(since, &stored)).await?;
    assert_eq!(
        handles(&listed["memories"]),
        [undated_too, undated, last_week, yesterday],
        "{listed}"
    );
    env.shutdown().await;
    Ok(())
}

/// However long ago a turn was said, it comes before one said on no known day,
/// here one stored after it.
#[tokio::test]
async fn an_undated_turn_comes_after_the_oldest_dated_one() -> TestResult {
    let env = Env::new("proxiima_turns_undated_last").await?;
    let mut ancient = turn("codex/a", "user", "ferry of the ancients", None);
    ancient["observed_at"] = json!("0000-01-01T00:00:00Z");
    let ancient = handle_of(&env.call(SAY, ancient).await?)?;
    let undated = say(&env, "codex/b", "user", "ferry at dusk", None).await?;
    let undated_too = say(&env, "codex/c", "user", "ferry at dawn", None).await?;
    let page = json!({"query": "ferry", "mode": "lexical", "schema_id": TURNS,
                      "order": "recency", "limit": 1});
    assert_eq!(paged(&env, page).await?, [ancient, undated_too, undated]);
    env.shutdown().await;
    Ok(())
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one conversation, taken away turn by turn
async fn a_found_turn_carries_the_line_after_it() -> TestResult {
    let env = Env::new("proxiima_turns_next_line").await?;
    let question = say(
        &env,
        "codex/chat",
        "user",
        "Which adapter for the kettle?",
        Some(-9),
    )
    .await?;
    let answer = say(
        &env,
        "codex/chat",
        "agent",
        "\n  The violet one. \nIt lies in the drawer.",
        Some(-8),
    )
    .await?;
    let thanks = say(&env, "codex/chat", "user", "Thanks, understood.", Some(-7)).await?;
    // The same message and another answer, as a fork leaves them.
    let first = env
        .call(
            SEARCH,
            json!({"query": "adapter kettle", "mode": "lexical"}),
        )
        .await?;
    let mut copy = turn("codex/fork", "user", "Which adapter for the kettle?", None);
    copy["observed_at"] = first["conversations"]["turns"][0]["turn"]["said_at"].clone();
    env.call(SAY, copy).await?;
    say(&env, "codex/fork", "agent", "The green one.", Some(-6)).await?;

    let search = json!({"query": "adapter kettle", "mode": "lexical"});
    let line = json!({"speaker": "agent", "line": "The violet one."});
    let found = env.call(SEARCH, search.clone()).await?;
    let hits = &found["conversations"]["turns"];
    assert_eq!(handles(hits), [question.as_str()], "{found}");
    assert_eq!(
        hits[0]["copies"].as_array().map(Vec::len),
        Some(1),
        "{found}"
    );
    assert_eq!(hits[0]["next_turn"], line, "{found}");
    assert!(!found.to_string().contains("green"), "{found}");
    let named = env
        .call(SEARCH, with(search.clone(), &json!({"schema_id": TURNS})))
        .await?;
    assert_eq!(named["memories"][0]["next_turn"], line, "{named}");
    let recalled = env.call(RECALL, json!({"query": "adapter kettle"})).await?;
    assert_eq!(recalled["conversations"]["turns"][0]["next_turn"], line);
    // A listing asks nothing and answers no line.
    let listed = env
        .call(SEARCH, json!({"order": "recency", "schema_id": TURNS}))
        .await?;
    assert!(!listed.to_string().contains("next_turn"), "{listed}");

    let last = env
        .call(SEARCH, json!({"query": "understood", "mode": "lexical"}))
        .await?;
    assert_eq!(handles(&last["conversations"]["turns"]), [thanks.as_str()]);
    assert_eq!(last["conversations"]["turns"][0].get("next_turn"), None);

    let long = "word ".repeat(80);
    say(
        &env,
        "codex/long",
        "user",
        "Tell me about the lighthouse.",
        Some(-3),
    )
    .await?;
    say(&env, "codex/long", "agent", &long, Some(-2)).await?;
    let found = env
        .call(SEARCH, json!({"query": "lighthouse", "mode": "lexical"}))
        .await?;
    assert_eq!(
        found["conversations"]["turns"][0]["next_turn"]["line"],
        json!(long.chars().take(160).collect::<String>()),
    );

    // A forgotten turn is passed over, as a read on from the hit passes it.
    env.call("core_forget", json!({"memory": answer})).await?;
    let found = env.call(SEARCH, search.clone()).await?;
    assert_eq!(
        found["conversations"]["turns"][0]["next_turn"],
        json!({"speaker": "user", "line": "Thanks, understood."}),
        "{found}"
    );
    assert!(!found.to_string().contains("violet"), "{found}");
    env.call("core_forget", json!({"memory": thanks})).await?;
    let found = env.call(SEARCH, search).await?;
    assert_eq!(found["conversations"]["turns"][0].get("next_turn"), None);

    // Several hits of one conversation each carry their own next line.
    let mut hits = Vec::new();
    for (speaker, text, said) in [
        ("user", "Is the harpoon ready?", -5),
        ("agent", "The harpoon is in the shed.", -4),
        ("user", "Thank you.", -3),
        ("agent", "Bring the harpoon back.", -2),
    ] {
        let turn = say(&env, "codex/shed", speaker, text, Some(said)).await?;
        if text.contains("harpoon") {
            hits.push(turn);
        }
    }
    let all = json!({"query": "harpoon", "mode": "lexical", "schema_id": TURNS});
    let found = env.call(SEARCH, all).await?;
    let lines: std::collections::BTreeMap<String, Option<&str>> = handles(&found["memories"])
        .into_iter()
        .zip(found["memories"].as_array().ok_or("memories")?)
        .map(|(handle, hit)| (handle, hit["next_turn"]["line"].as_str()))
        .collect();
    let expected = [
        Some("The harpoon is in the shed."),
        Some("Thank you."),
        None,
    ];
    assert_eq!(lines, hits.into_iter().zip(expected).collect(), "{found}");
    env.shutdown().await;
    Ok(())
}

/// A decision is often the person's answer to what the agent suggested, and
/// names nothing of the question: a found question carries it too.
#[tokio::test]
async fn a_found_turn_carries_what_the_person_said_to_the_agent() -> TestResult {
    let env = Env::new("proxiima_turns_person_reply").await?;
    let mut said = Vec::new();
    for (speaker, text, minutes) in [
        ("user", "Which ferry for the harbour trip?", -9),
        ("agent", "I suggest the morning ferry.", -8),
        ("agent", "It costs less.", -7),
        ("user", "\n The noon one then. \nAnd bring a coat.", -6),
        ("user", "Two seats.", -5),
    ] {
        said.push(say(&env, "codex/trip", speaker, text, Some(minutes)).await?);
    }
    let suggested = json!({"speaker": "agent", "line": "I suggest the morning ferry."});
    let search = |query: &str| json!({"query": query, "mode": "lexical"});
    let found = env.call(SEARCH, search("harbour trip")).await?;
    let paged = with(search("harbour trip"), &json!({"schema_id": TURNS}));
    let paged = env.call(SEARCH, paged).await?;
    let recalled = env.call(RECALL, json!({"query": "harbour trip"})).await?;
    for (hit, answer) in [
        (&found["conversations"]["turns"][0], &found),
        (&paged["memories"][0], &paged),
        (&recalled["conversations"]["turns"][0], &recalled),
    ] {
        assert_eq!(hit["next_turn"], suggested, "{answer}");
        assert_eq!(hit["person_reply"], "The noon one then.", "{answer}");
    }

    // Where the person spoke next, `next_turn` is the reply.
    let costs = env.call(SEARCH, search("costs less")).await?;
    let hit = &costs["conversations"]["turns"][0];
    assert_eq!(hit["next_turn"]["line"], "The noon one then.", "{costs}");
    assert_eq!(hit.get("person_reply"), None, "{costs}");

    // A forgotten reply is passed over, and with the last one the field goes.
    env.call("core_forget", json!({"memory": said[3]})).await?;
    let found = env.call(SEARCH, search("harbour trip")).await?;
    let hit = &found["conversations"]["turns"][0];
    assert_eq!(hit["person_reply"], "Two seats.", "{found}");
    env.call("core_forget", json!({"memory": said[4]})).await?;
    let found = env.call(SEARCH, search("harbour trip")).await?;
    let hit = &found["conversations"]["turns"][0];
    assert_eq!(hit["next_turn"], suggested, "{found}");
    assert_eq!(hit.get("person_reply"), None, "{found}");
    env.shutdown().await;
    Ok(())
}

/// What matches a question is often the agent's confirmation, which can leave
/// out what the person decided: it shows the words it replies to.
#[tokio::test]
async fn a_found_turn_of_the_agent_carries_what_it_replies_to() -> TestResult {
    let env = Env::new("proxiima_turns_replies_to").await?;
    let mut said = Vec::new();
    for (speaker, text, minutes) in [
        ("agent", "Welcome to the market planner.", -9),
        ("user", "Saturday is gone.", -8),
        ("user", "\n sunday then \nsame spot", -7),
        ("agent", "One moment.", -6),
        ("agent", "The stall is moved.", -5),
    ] {
        said.push(say(&env, "codex/stall", speaker, text, Some(minutes)).await?);
    }
    let search = |query: &str| json!({"query": query, "mode": "lexical"});
    let paged = with(search("stall"), &json!({"schema_id": TURNS}));
    let found = env.call(SEARCH, search("stall")).await?;
    let paged = env.call(SEARCH, paged).await?;
    let recalled = env.call(RECALL, json!({"query": "stall"})).await?;
    for (hit, answer) in [
        (&found["conversations"]["turns"][0], &found),
        (&paged["memories"][0], &paged),
        (&recalled["conversations"]["turns"][0], &recalled),
    ] {
        assert_eq!(hit["replies_to"], "sunday then", "{answer}");
        assert_eq!(hit.get("next_turn"), None, "{answer}");
    }

    // The person's own turn replies to nothing, whatever they said before it,
    // nor does an agent's first one.
    for query in ["sunday", "Welcome"] {
        let found = env.call(SEARCH, search(query)).await?;
        let hit = &found["conversations"]["turns"][0];
        assert!(hit["next_turn"].is_object(), "{found}");
        assert_eq!(hit.get("replies_to"), None, "{found}");
    }

    // Forgotten words are passed over, as after a turn.
    env.call("core_forget", json!({"memory": said[2]})).await?;
    let found = env.call(SEARCH, search("stall")).await?;
    let hit = &found["conversations"]["turns"][0];
    assert_eq!(hit["replies_to"], "Saturday is gone.", "{found}");
    env.shutdown().await;
    Ok(())
}

/// A reader of two spaces holds a turn of each under one conversation ID.
/// The other space's turn is not the next one of theirs.
#[tokio::test]
async fn another_owners_turn_is_no_next_turn() -> TestResult {
    let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
    let writer = OwnerId::from(UserId::new(Uuid::now_v7()));
    let env = Env::in_owner("proxiima_turns_next_owner", group, writer).await?;
    let member = OwnerId::from(UserId::new(Uuid::now_v7()));
    let authz = env.stored_member(member, Role::viewer()).await?;
    env.call_as_with_role(
        member,
        Role::admin(),
        SAY,
        turn("codex/team", "user", "Where is the anchor?", Some(-3)),
    )
    .await?;
    say(&env, "codex/team", "agent", "In the boathouse.", Some(-2)).await?;

    let ask = |query: &str| json!({"query": query, "mode": "lexical", "all_spaces": true});
    let theirs = env
        .call_as_member(member, &authz, SEARCH, ask("boathouse"))
        .await?;
    assert_eq!(
        theirs["conversations"]["turns"].as_array().map(Vec::len),
        Some(1),
        "control: the member reads the group's turn: {theirs}"
    );
    let own = env
        .call_as_member(member, &authz, SEARCH, ask("anchor"))
        .await?;
    let hit = &own["conversations"]["turns"][0];
    assert!(hit.is_object(), "{own}");
    assert_eq!(hit.get("next_turn"), None, "{own}");
    assert!(!own.to_string().contains("boathouse"), "{own}");
    // Nor is what a person said there the reply to their own agent.
    say(
        &env,
        "codex/team",
        "user",
        "Behind the boathouse.",
        Some(-1),
    )
    .await?;
    let answer = turn("codex/team", "agent", "I do not know.", Some(-2));
    env.call_as_with_role(member, Role::admin(), SAY, answer)
        .await?;
    let own = env
        .call_as_member(member, &authz, SEARCH, ask("anchor"))
        .await?;
    let hit = &own["conversations"]["turns"][0];
    assert_eq!(hit["next_turn"]["line"], "I do not know.", "{own}");
    assert_eq!(hit.get("person_reply"), None, "{own}");
    env.shutdown().await;
    Ok(())
}

thread_local! {
    /// The statements the counted reads of this thread sent.
    static STATEMENTS: Cell<usize> = const { Cell::new(0) };
}

/// The span of a counted read. The host's workers run on the same thread, outside
/// it.
const COUNTED: &str = "counted read";

/// Counts them on the thread that sends them. It is the process's subscriber:
/// one of a thread alone misses a callsite another test's thread met first.
struct Statements;

impl<S> tracing_subscriber::Layer<S> for Statements
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let counted = context
            .event_scope(event)
            .is_some_and(|mut spans| spans.any(|span| span.name() == COUNTED));
        if !counted || event.metadata().target() != "sqlx::query" {
            return;
        }
        let mut statement = Statement::default();
        event.record(&mut statement);
        STATEMENTS.set(STATEMENTS.get() + usize::from(!statement.asks_for_a_type));
    }
}

/// sqlx asks for a type once on each connection the pool opens, so how often a
/// read does depends on the connections it meets.
#[derive(Default)]
struct Statement {
    asks_for_a_type: bool,
}

impl tracing::field::Visit for Statement {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "summary" {
            self.asks_for_a_type = format!("{value:?}").contains("SELECT pg_type.oid");
        }
    }
}

/// `read`'s answer and the statements it sent, on a runtime of one thread.
pub(super) async fn statements_of<T>(read: impl Future<Output = T>) -> (T, usize) {
    use tracing::Instrument as _;
    use tracing_subscriber::layer::SubscriberExt as _;
    static COUNTING: std::sync::Once = std::sync::Once::new();
    COUNTING.call_once(|| {
        tracing::subscriber::set_global_default(tracing_subscriber::registry().with(Statements))
            .expect("no other test of this binary sets one");
    });
    let before = STATEMENTS.get();
    let answer = read.instrument(tracing::info_span!(COUNTED)).await;
    (answer, STATEMENTS.get() - before)
}

/// `env`'s storage on a pool of one connection, so that every read meets the same
/// one.
async fn one_connection(env: &Env) -> TestResult<PgStorage> {
    let platform = sqlx::PgPool::connect(env.platform_url()).await?;
    let platform = PgPlatformScope::new(platform, &["proxiima_core"]).await?;
    let one = PgPoolConfig {
        max_connections: 1,
        ..PgPoolConfig::default()
    };
    Ok(
        PgStorage::connect_with_config(env.runtime_url(), one, PgTuning::default(), platform, 0)
            .await?,
    )
}

/// The next turns of every hit and the person's replies are read in one
/// statement.
#[tokio::test]
async fn the_next_turns_cost_one_statement() -> TestResult {
    use proxiima_core::storage::MemoryGraphIdentity;
    use proxiima_core::{FactPayload as _, MemoryId, SchemaVersion, UtteranceV1};

    let env = Env::new("proxiima_turns_next_cost").await?;
    let mut said = Vec::new();
    say(&env, "codex/one", "user", "solitary lantern", Some(-9)).await?;
    say(&env, "codex/one", "agent", "yes", Some(-8)).await?;
    say(&env, "codex/one", "user", "good", Some(-7)).await?;
    for number in 0..8 {
        let conversation = format!("codex/many-{number}");
        let text = format!("common lantern {number}");
        said.push(say(&env, &conversation, "user", &text, Some(-7)).await?);
        say(&env, &conversation, "agent", "yes", Some(-6)).await?;
        say(&env, &conversation, "user", "good", Some(-5)).await?;
    }

    let statements = async |query: &str, hits: usize| -> TestResult<usize> {
        let search = json!({"query": query, "mode": "lexical", "schema_id": TURNS});
        let (answer, sent) = statements_of(env.call(SEARCH, search)).await;
        let answer = answer?;
        let found = answer["memories"].as_array().ok_or("memories")?;
        assert_eq!(found.len(), hits, "{answer}");
        let shown =
            |hit: &Value| hit["next_turn"]["line"] == "yes" && hit["person_reply"] == "good";
        assert!(found.iter().all(shown), "{answer}");
        Ok(sent)
    };
    let of_one = statements("solitary", 1).await?;
    let of_eight = statements("common", 8).await?;
    assert!(of_one > 0, "the statements are counted");
    assert_eq!(of_eight, of_one, "no statement per hit");

    // The same payload read with and without the next turns.
    let pg = one_connection(&env).await?;
    let scope = proxiima_core::test_fixtures::owner_scope_for_tests(&[env.owner]);
    let turns: Vec<MemoryId> = said
        .iter()
        .map(|handle| Ok(MemoryId::new(handle.parse()?)))
        .collect::<TestResult<_>>()?;
    let identities: Vec<_> = turns
        .iter()
        .map(|memory_id| MemoryGraphIdentity {
            memory_id: *memory_id,
            owner: env.owner,
            kind: proxiima_core::EntityKind::Fact,
            schema_id: UtteranceV1::schema_id(),
        })
        .collect();
    let schemas = [proxiima_core::read_models::MemorySchemaSpec::new(
        proxiima_core::EntityKind::Fact,
        UtteranceV1::schema_id(),
        SchemaVersion::new(UtteranceV1::SCHEMA_VERSION),
        UtteranceV1::sidecar_table().map(str::to_owned),
    )];
    let read = |next: usize| {
        pg.load_memory_graph_payloads(Some(&scope), &identities, &schemas, true, &turns[..next])
    };
    let (rows, none) = statements_of(read(0)).await;
    assert!(
        rows?
            .iter()
            .all(|row| row.next_turn.is_none() && row.person_reply.is_none())
    );
    for next in [1, 8] {
        let (rows, sent) = statements_of(read(next)).await;
        for row in rows? {
            let asked = turns[..next].contains(&row.memory_id);
            assert_eq!(row.next_turn.is_some(), asked);
            assert_eq!(row.person_reply.is_some(), asked);
        }
        assert_eq!(
            sent,
            none + 1,
            "{next} next turns, {none} statements without"
        );
    }

    // A turn that has left the space it was found in is as one that is gone.
    let mut moved = identities.clone();
    moved[0].owner = super::decisions::someone();
    moved.push(identities[0].clone());
    let rows = pg
        .load_memory_graph_payloads(Some(&scope), &moved, &schemas, true, &turns)
        .await?;
    let kept: Vec<_> = rows.iter().map(|row| row.memory_id).collect();
    assert_eq!(kept, [&turns[1..], &turns[..1]].concat());
    // Its conversation, which the other space may hold now, is not read either.
    let alone = |next: usize| {
        pg.load_memory_graph_payloads(Some(&scope), &moved[..1], &schemas, true, &turns[..next])
    };
    let (rows, without) = statements_of(alone(0)).await;
    assert!(rows?.is_empty());
    let (rows, with) = statements_of(alone(1)).await;
    assert!(rows?.is_empty());
    assert_eq!(with, without, "nothing is read around a turn that has left");
    env.shutdown().await;
    Ok(())
}
