//! A noted sentence is proven when its turn is stored
//! (`Proxiima.Decisions.arrive`).

use super::super::space_authz;
use super::erase_cause::{DELETED, conversation};
use super::*;
use proxiima_storage_pg::test_fixtures::wait_for_lock_waiters;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// A made-up turn: who, at which minute, and what.
type Turn<'a> = (&'a str, u8, &'a str);

const ASKED: Turn = ("agent", 1, "Shall we close early?");
const YES: Turn = ("user", 2, "Yes.");

fn stored(conversation: &str, (speaker, minute, text): Turn) -> Value {
    json!({"conversation_id": conversation, "speaker": speaker, "text": text,
           "observed_at": format!("2026-03-02T09:{minute:02}:00Z"),
           "idempotency_key": format!("{conversation} {minute} {speaker} {text}")})
}

fn said(conversation: &str, (speaker, _, words): Turn) -> Value {
    json!({"said": words, "conversation_id": conversation,
           "speaker": if speaker == "user" { "person" } else { "agent" }})
}

/// The question and the answer to it.
fn pair(conversation: &str, question: Turn, answer: Turn) -> Value {
    let mut yes = said(conversation, answer);
    yes["answers"] = json!(0);
    json!([said(conversation, question), yes])
}

fn proofs(why: &Value) -> Vec<&str> {
    why["sentences"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["proof"].as_str().unwrap())
        .collect()
}

impl Shop {
    async fn arrive(&self, conversation: &str, turn: Turn<'_>) -> TestResult<String> {
        let turn = stored(conversation, turn);
        handle_of(&self.call("core_record_utterance", turn).await?)
    }

    async fn arrive_batch(&self, conversation: &str, turns: &[Turn<'_>]) -> TestResult {
        let turns: Vec<_> = turns
            .iter()
            .map(|turn| stored(conversation, *turn))
            .collect();
        self.call("core_record_utterance_batch", json!({"turns": turns}))
            .await?;
        Ok(())
    }

    async fn decide(&self, rests_on: Value) -> TestResult<String> {
        let made = self
            .call(DECIDE, json!({"statement": SLOTS, "rests_on": rests_on}))
            .await?;
        handle_of(&made)
    }

    /// The originals without what a proof writes, as text.
    // `Proxiima.Decisions.arrivalWrites`.
    async fn all_but_the_proof(&self) -> TestResult<Vec<String>> {
        let vectors: Value =
            serde_json::from_str(include_str!("../../../../core/tests/ledger_vectors.json"))?;
        let written: Vec<&str> = vectors["Proxiima.Decisions.arrivalWrites"]
            .as_array()
            .ok_or("vectors")?
            .iter()
            .filter(|row| row["out"] == true)
            .map(|row| match row["in"][0].as_str() {
                Some("saidAt") => "said_at",
                Some("recordedApart") => "recorded_apart",
                Some(column) => column,
                None => panic!("{row}"),
            })
            .collect();
        assert_eq!(written.len(), 5);
        let admin = self.env.admin().await?;
        let rows = sqlx::query_scalar(
            "SELECT (to_jsonb(o) - $1::text[])::text
               FROM proxiima_core.decision_sentence_original o ORDER BY slot",
        )
        .bind(written)
        .fetch_all(&admin)
        .await?;
        admin.close().await;
        Ok(rows)
    }

    /// The proofs of `decision`, in the order it was given its sentences.
    async fn proofs(&self, decision: &str) -> TestResult<Vec<String>> {
        let why = self.why(decision).await?;
        Ok(proofs(&why).into_iter().map(str::to_owned).collect())
    }
}

#[tokio::test]
async fn decision_arrival_proves_a_noted_sentence() -> TestResult {
    let shop = Shop::new("proxiima_arrival").await?;
    for batch in [false, true] {
        let conversation = format!("codex/{batch}");
        let spoken = ("user", 3, "The line was long.  Make\nit 15.");
        let noted =
            json!([{"said": FIFTEEN, "speaker": "person", "conversation_id": conversation}]);
        let decision = shop.decide(noted).await?;
        let before = shop.why(&decision).await?["sentences"]["items"][0].clone();
        assert_eq!(before["proof"], "noted");
        assert_eq!(before["said_at"], Value::Null);
        assert_eq!(before["tool"], Value::Null);
        let kept = shop.all_but_the_proof().await?;

        if batch {
            shop.arrive_batch(&conversation, &[spoken, ("agent", 4, "Done.")])
                .await?;
        } else {
            shop.arrive(&conversation, spoken).await?;
        }
        let why = shop.why(&decision).await?;
        let after = &why["sentences"]["items"][0];
        assert_eq!(after["proof"], "proven", "{why}");
        assert_eq!(after["said_at"], "2026-03-02T09:03:00Z");
        assert_eq!(after["tool"], "codex");
        assert_eq!(after["turn_stored"], true);
        for same in ["text", "speaker", "sentence", "conversation", "given"] {
            assert_eq!(after[same], before[same], "{same}");
        }
        assert_eq!(shop.all_but_the_proof().await?, kept);
        // The row that follows the decision says the same.
        let differing: i64 = shop
            .count(
                "SELECT count(*) FROM proxiima_core.decision_sentence s
                   JOIN proxiima_core.decision_sentence_original o USING (t, slot)
                  WHERE (s.words, s.speaker, s.proof, s.said_at, s.tool, s.recorded_apart)
                        IS DISTINCT FROM
                        (o.words, o.speaker, o.proof, o.said_at, o.tool, o.recorded_apart)",
            )
            .await?;
        assert_eq!(differing, 0);
    }
    shop.env.shutdown().await;
    Ok(())
}

/// After each turn a decision recorded before all of them has the proofs of
/// one recorded now, and whatever the order of arrival it ends with every
/// proof a decision recorded after the last turn gets.
// `Proxiima.Decisions.a_late_turn_proves_what_a_late_decision_would`,
// `Causa.Decisions.arrival_misses_nothing`.
#[tokio::test]
async fn decision_arrival_proves_what_a_late_decision_would() -> TestResult {
    const DOOR: Turn = ("agent", 3, "Shall we paint the door?");
    const PLEASE: Turn = ("user", 4, "Yes. Make it blue.");
    const TURNS: [Turn; 4] = [ASKED, YES, DOOR, PLEASE];
    let shop = Shop::new("proxiima_arrival_order").await?;
    let orders: Vec<[usize; 4]> = (0..256)
        .map(|n| [n & 3, n >> 2 & 3, n >> 4 & 3, n >> 6 & 3])
        .filter(|order| (0..4).all(|at| order.contains(&at)))
        .collect();
    assert_eq!(orders.len(), 24);
    for (number, order) in orders.iter().enumerate() {
        let conversation = format!("codex/{number}");
        let quotes = [
            pair(&conversation, ASKED, YES),
            pair(&conversation, DOOR, ("user", 4, "Yes.")),
            pair(&conversation, ASKED, ("user", 4, "Make it blue.")),
            json!([said(&conversation, ("user", 4, "Make it blue."))]),
            json!([said(&conversation, ("user", 4, "Make it red."))]),
            json!([said(&conversation, ("agent", 2, "Yes."))]),
        ];
        let mut early = Vec::new();
        for quote in &quotes {
            early.push(shop.decide(quote.clone()).await?);
        }
        let said_in_order = order.is_sorted();
        for (at, turn) in order.iter().enumerate() {
            shop.arrive(&conversation, TURNS[*turn]).await?;
            if !said_in_order && at < 3 {
                continue;
            }
            for (quote, early) in quotes.iter().zip(&early) {
                let late = shop.decide(quote.clone()).await?;
                let (early, late) = (shop.proofs(early).await?, shop.proofs(&late).await?);
                if said_in_order {
                    assert_eq!(early, late, "{quote} after {at}");
                }
                for (early, late) in early.iter().zip(&late) {
                    assert!(
                        early == "proven" || late == "noted",
                        "{order:?}: {quote} is {early}, and {late} for a late decision"
                    );
                }
            }
        }
        // The controls: what is proven in the end, and what never is.
        let mut ends = Vec::new();
        for decision in &early {
            ends.push(shop.proofs(decision).await?.join(" "));
        }
        assert_eq!(ends[..2], ["proven proven", "proven proven"], "{order:?}");
        assert_eq!(ends[3..], ["proven", "noted", "noted"], "{order:?}");
    }
    shop.env.shutdown().await;
    Ok(())
}

/// A question whose turn arrives after its answer proves both, also where the
/// agent named the conversation for the question alone.
// `Proxiima.Decisions.a_yes_waits_for_its_question`.
#[tokio::test]
async fn decision_arrival_of_the_question_proves_its_answer() -> TestResult {
    let shop = Shop::new("proxiima_arrival_question").await?;
    let mut rests_on = pair(CONVERSATION, ASKED, YES);
    rests_on[1]
        .as_object_mut()
        .unwrap()
        .remove("conversation_id");
    let decision = shop.decide(rests_on).await?;
    shop.arrive(CONVERSATION, YES).await?;
    assert_eq!(shop.proofs(&decision).await?, ["noted", "noted"]);
    shop.arrive(CONVERSATION, ASKED).await?;
    assert_eq!(shop.proofs(&decision).await?, ["proven", "proven"]);
    shop.env.shutdown().await;
    Ok(())
}

/// A sentence noted without a conversation waits for no turn, whatever is
/// stored after it.
#[tokio::test]
async fn decision_arrival_proves_nothing_without_a_conversation() -> TestResult {
    let shop = Shop::new("proxiima_arrival_unnamed").await?;
    let unnamed = json!([
        {"said": "Shall we close early?", "speaker": "agent"},
        {"said": "Yes.", "speaker": "person", "answers": 0},
        {"said": FIFTEEN, "speaker": "person"}
    ]);
    let decision = shop.decide(unnamed).await?;
    let named = shop
        .decide(json!([said(CONVERSATION, ("user", 3, FIFTEEN))]))
        .await?;
    for turn in [("user", 3, FIFTEEN), YES, ASKED] {
        shop.arrive(CONVERSATION, turn).await?;
    }
    assert_eq!(shop.proofs(&named).await?, ["proven"]);
    assert_eq!(shop.proofs(&decision).await?, ["noted", "noted", "noted"]);
    shop.env.shutdown().await;
    Ok(())
}

/// An older "Yes." answers another question, and a turn given to the group
/// still stands between.
#[tokio::test]
async fn decision_arrival_of_an_older_yes_proves_nothing() -> TestResult {
    const PRICES: Turn = ("agent", 3, "Shall I delete the old price list?");
    let shop = Shop::new("proxiima_arrival_yes").await?;
    let decision = shop.decide(pair("codex/older", PRICES, YES)).await?;
    for turn in [ASKED, YES, PRICES] {
        shop.arrive("codex/older", turn).await?;
    }
    assert_eq!(shop.proofs(&decision).await?, ["proven", "noted"]);

    let decision = shop
        .decide(pair("codex/moved", ASKED, ("user", 4, "Yes.")))
        .await?;
    shop.arrive("codex/moved", ASKED).await?;
    let between = shop.arrive("codex/moved", PRICES).await?;
    shop.give_to_group(&between).await?;
    shop.arrive("codex/moved", ("user", 4, "Yes.")).await?;
    assert_eq!(shop.proofs(&decision).await?, ["proven", "noted"]);
    shop.env.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn decision_arrival_of_a_piece_proves_no_edge() -> TestResult {
    let shop = Shop::new("proxiima_arrival_pieces").await?;
    let first = ("user", 1, "It is late. Whatever you do, don't");
    let last = ("user", 1, "make it fifteen. We open at ten. Thanks");
    for case in ["one by one", "in one batch", "back to front"] {
        let rests_on = json!([
            said(case, ("user", 1, "make it fifteen.")),
            said(case, ("user", 1, "We open at ten."))
        ]);
        let decision = shop.decide(rests_on).await?;
        match case {
            "one by one" => {
                shop.arrive(case, first).await?;
                shop.arrive(case, last).await?;
            }
            "in one batch" => shop.arrive_batch(case, &[first, last]).await?,
            _ => shop.arrive_batch(case, &[last, first]).await?,
        }
        assert_eq!(shop.proofs(&decision).await?, ["noted", "proven"], "{case}");
    }
    shop.env.shutdown().await;
    Ok(())
}

/// Turns in the order said: who, whether at a supplied time, and what. The
/// supplied time is one for all of them.
type Untimed<'a> = (&'a str, bool, &'a str);

fn undated(conversation: &str, turns: &[Untimed<'_>]) -> Vec<Value> {
    let turn = |(at, (speaker, timed, text)): (usize, &Untimed<'_>)| {
        let mut turn = json!({"conversation_id": conversation, "speaker": speaker, "text": text,
                              "idempotency_key": format!("{conversation} {at}")});
        if *timed {
            turn["observed_at"] = json!("2026-03-02T09:00:00Z");
        }
        turn
    };
    turns.iter().enumerate().map(turn).collect()
}

const GATE: Untimed = ("user", false, "Open the gate at nine.");
const CLOSE: Untimed = ("agent", false, "Shall it close at ten?");
const PLEASE: Untimed = ("user", false, "Yes, please.");
const DOOR: Untimed = ("agent", false, "Shall we paint the door?");
const BLUE: Untimed = ("user", false, "Make it blue.");

/// `turns` as an agent quotes them, each answer with its question's place.
fn quoted(conversation: &str, turns: &[(Untimed<'_>, Option<usize>)]) -> Value {
    let sentence = |((speaker, _, words), answers): &(Untimed<'_>, Option<usize>)| {
        let mut sentence = said(conversation, (speaker, 0, words));
        if let Some(question) = answers {
            sentence["answers"] = json!(question);
        }
        sentence
    };
    turns.iter().map(sentence).collect()
}

impl Shop {
    /// Store `turns` in one batch. Says whether all of them have one time.
    async fn send(&self, conversation: &str, turns: &[Untimed<'_>]) -> TestResult<bool> {
        let turns = undated(conversation, turns);
        self.call("core_record_utterance_batch", json!({"turns": turns}))
            .await?;
        let admin = self.env.admin().await?;
        let times: i64 = sqlx::query_scalar(
            "SELECT count(DISTINCT m.occurred_at) FROM proxiima_core.memory m
               JOIN proxiima_core.utterance_v1 u USING (t) WHERE u.conversation_id = $1",
        )
        .bind(conversation)
        .fetch_one(&admin)
        .await?;
        admin.close().await;
        Ok(times == 1)
    }
}

/// Turns sent in one batch without a time are stored in one moment. The moment
/// makes them no pieces of one message, and an answer still follows its own
/// question, whether the decision, its share or the batch comes first.
// `Proxiima.Decisions.a_shared_moment_of_storing_joins_nothing`,
// `Proxiima.Decisions.storing_keeps_the_order_sent`.
#[tokio::test]
async fn decision_arrival_of_a_batch_without_times_proves_its_turns() -> TestResult {
    let shop = Shop::new("proxiima_arrival_untimed").await?;
    let noted = "noted";
    let proven = "proven";
    let cases: [(&[Untimed<'_>], Vec<(Untimed<'_>, Option<usize>)>, &[&str]); 6] = [
        (
            &[GATE, CLOSE, PLEASE],
            vec![(GATE, None), (CLOSE, None), (PLEASE, Some(1))],
            &[proven, proven, proven],
        ),
        // Two questions with their answers, all in one moment.
        (
            &[CLOSE, PLEASE, DOOR, BLUE],
            vec![
                (CLOSE, None),
                (PLEASE, Some(0)),
                (DOOR, None),
                (BLUE, Some(2)),
            ],
            &[proven, proven, proven, proven],
        ),
        // Neither answer belongs to the other question.
        (
            &[CLOSE, PLEASE, DOOR, BLUE],
            vec![
                (CLOSE, None),
                (BLUE, Some(0)),
                (DOOR, None),
                (PLEASE, Some(2)),
            ],
            &[proven, noted, proven, noted],
        ),
        // Directly after each other, one speaker's turns may be one message.
        (
            &[GATE, BLUE, CLOSE],
            vec![(GATE, None), (BLUE, None), (CLOSE, None)],
            &[noted, noted, proven],
        ),
        (
            &[CLOSE, PLEASE, BLUE],
            vec![(CLOSE, None), (PLEASE, Some(0)), (BLUE, None)],
            &[proven, noted, noted],
        ),
        // The question that was asked last is the one that was answered.
        (
            &[DOOR, GATE, CLOSE, PLEASE],
            vec![(DOOR, None), (PLEASE, Some(0)), (GATE, Some(0))],
            &[proven, noted, proven],
        ),
    ];
    for order in ["the batch", "the decision", "the share"] {
        for (number, (turns, quotes, expected)) in cases.iter().enumerate() {
            let mut in_one_moment = false;
            for round in 0..20 {
                let conversation = format!("codex/{order} {number} {round}");
                let quotes = quoted(&conversation, quotes);
                let read = match order {
                    "the batch" => {
                        in_one_moment = shop.send(&conversation, turns).await?;
                        shop.decide(quotes).await?
                    }
                    "the decision" => {
                        let decision = shop.decide(quotes).await?;
                        in_one_moment = shop.send(&conversation, turns).await?;
                        decision
                    }
                    _ => {
                        let made = shop.correct_as(&shop.me, quotes).await?;
                        let give = (0..expected.len()).map(|at| slot(&made, at)).collect();
                        let shared = shop.share_as(&shop.me, &handle_of(&made)?, give).await?;
                        in_one_moment = shop.send(&conversation, turns).await?;
                        let joined = handle_of(&shared)?;
                        let theirs = shop.colleague_why(&joined).await?;
                        assert_eq!(
                            proof_of_each(&theirs, &quotes),
                            *expected,
                            "{number}: {theirs}"
                        );
                        joined
                    }
                };
                let why = shop.why(&read).await?;
                assert_eq!(
                    proof_of_each(&why, &quotes),
                    *expected,
                    "{order} first, {number}: {why}"
                );
                if in_one_moment {
                    break;
                }
            }
            assert!(in_one_moment, "no batch was stored in one moment");
        }
    }
    shop.env.shutdown().await;
    Ok(())
}

/// The proof of each of `quotes`, in their order.
fn proof_of_each<'w>(why: &'w Value, quotes: &Value) -> Vec<&'w str> {
    let items = why["sentences"]["items"].as_array().unwrap();
    let proof = |quote: &Value| {
        let item = items.iter().find(|item| item["text"] == quote["said"]);
        item.unwrap()["proof"].as_str().unwrap()
    };
    quotes.as_array().unwrap().iter().map(proof).collect()
}

/// One supplied time among turns with the same time leaves the doubt for all of
/// them, also for the one stored in just that moment.
// `Proxiima.Decisions.SameTime.supplied`.
#[tokio::test]
async fn decision_arrival_of_a_supplied_time_leaves_the_doubt() -> TestResult {
    let shop = Shop::new("proxiima_arrival_supplied").await?;
    let conversation = "codex/1";
    shop.send(conversation, &[GATE]).await?;
    let admin = shop.env.admin().await?;
    let stored: OffsetDateTime = sqlx::query_scalar(
        "SELECT m.occurred_at FROM proxiima_core.memory m
           JOIN proxiima_core.utterance_v1 u USING (t) WHERE u.conversation_id = $1",
    )
    .bind(conversation)
    .fetch_one(&admin)
    .await?;
    admin.close().await;
    for (speaker, _, text) in [CLOSE, BLUE] {
        let turn = json!({"conversation_id": conversation, "speaker": speaker, "text": text,
                          "observed_at": stored.format(&Rfc3339)?, "idempotency_key": text});
        shop.call("core_record_utterance", turn).await?;
    }
    let quotes = quoted(conversation, &[(GATE, None), (CLOSE, None), (BLUE, None)]);
    let why = shop.why(&shop.decide(quotes.clone()).await?).await?;
    assert_eq!(
        proof_of_each(&why, &quotes),
        ["noted", "proven", "noted"],
        "{why}"
    );
    shop.env.shutdown().await;
    Ok(())
}

/// A batch proves what the same turns prove one by one, in every order of
/// speakers and with every choice of turns that name a time.
#[tokio::test]
async fn decision_arrival_of_a_batch_proves_what_its_turns_would() -> TestResult {
    let shop = Shop::new("proxiima_arrival_set").await?;
    let words = [
        "Zebras at nine.",
        "Quaggas at ten.",
        "Okapis sleep.",
        "Tapirs swim.",
    ];
    let mut in_one_moment = 0;
    let shapes = (0..64_u32)
        .map(|n| (3, n & 7, n >> 3))
        .chain((0..16).map(|n| (4, n, 0)));
    for (number, (length, users, timed)) in shapes.enumerate() {
        let turns: Vec<Untimed<'_>> = (0..length)
            .map(|at| {
                let speaker = if users >> at & 1 == 1 {
                    "user"
                } else {
                    "agent"
                };
                (speaker, timed >> at & 1 == 1, words[at])
            })
            .collect();
        // Every turn, and every later answer to every question.
        let mut quotes = vec![turns.iter().map(|turn| (*turn, None)).collect::<Vec<_>>()];
        for (at, question) in turns.iter().enumerate() {
            for answer in turns.iter().skip(at + 1) {
                if (question.0, answer.0) == ("agent", "user") {
                    quotes.push(vec![(*question, None), (*answer, Some(0))]);
                }
            }
        }
        let mut found = Vec::new();
        for batch in [true, false] {
            let conversation = format!("codex/{number} {batch}");
            if batch {
                let one = shop.send(&conversation, &turns).await?;
                in_one_moment += usize::from(one && timed == 0);
            } else {
                for turn in undated(&conversation, &turns) {
                    shop.call("core_record_utterance", turn).await?;
                }
            }
            let mut proofs = Vec::new();
            for quotes in &quotes {
                let quotes = quoted(&conversation, quotes);
                let why = shop.why(&shop.decide(quotes.clone()).await?).await?;
                proofs.push(proof_of_each(&why, &quotes).join(" "));
            }
            found.push(proofs);
        }
        assert_eq!(found[0], found[1], "{turns:?}");
    }
    assert!(in_one_moment > 5, "{in_one_moment}");
    shop.env.shutdown().await;
    Ok(())
}

/// A sentence that an earlier build left `noted` beside its stored turn gets
/// its proof with the next write that looks at the conversation: a turn said
/// at most five minutes after the decision, or a decision that notes a
/// sentence of it. A read changes nothing, nor does the same batch again, nor
/// a turn said later.
#[tokio::test]
async fn decision_arrival_looks_again_at_a_sentence_left_noted() -> TestResult {
    let shop = Shop::new("proxiima_arrival_left").await?;
    let turns = [GATE, CLOSE, PLEASE];
    let quotes = [(GATE, None), (CLOSE, None), (PLEASE, Some(1))];
    for (heals, proven) in [
        ("a read", false),
        ("the same batch", false),
        ("a later turn", false),
        ("a turn", true),
        ("a decision", true),
    ] {
        let decision = shop.decide(quoted(heals, &quotes)).await?;
        shop.send(heals, &turns).await?;
        assert_eq!(shop.proofs(&decision).await?, ["proven"; 3]);
        // What the earlier build left: the two sentences of the person.
        let admin = shop.env.admin().await?;
        for table in ["decision_sentence_original", "decision_sentence"] {
            let mut sql = proxiima_core::SqlText::new("UPDATE proxiima_core.");
            sql.push(table)
                .push(" SET proof = 'noted', said_at = NULL, tool = NULL, recorded_apart = false");
            if table == "decision_sentence_original" {
                sql.push(", turn = NULL");
            }
            sql.push(" WHERE t = $1 AND speaker = 'person'");
            let left = sqlx::query(sql)
                .bind(Uuid::parse_str(&decision)?)
                .execute(&admin)
                .await?;
            assert_eq!(left.rows_affected(), 2);
        }
        admin.close().await;
        match heals {
            "a read" => {}
            "the same batch" => {
                shop.send(heals, &turns).await?;
            }
            "a later turn" => {
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                let later = OffsetDateTime::now_utc() + time::Duration::seconds(5 * 60 - 1);
                let turn = json!({"conversation_id": heals, "speaker": "agent", "text": "Done.",
                                  "observed_at": later.format(&Rfc3339)?,
                                  "idempotency_key": heals});
                shop.call("core_record_utterance", turn).await?;
            }
            "a turn" => {
                shop.arrive(heals, ("agent", 1, "Hello.")).await?;
            }
            _ => {
                shop.decide(json!([said(heals, ("user", 1, "Paint the gate."))]))
                    .await?;
            }
        }
        let expected = if proven { "proven" } else { "noted" };
        assert_eq!(
            shop.proofs(&decision).await?,
            [expected, "proven", expected],
            "{heals}"
        );
    }
    shop.env.shutdown().await;
    Ok(())
}

/// What a colleague says under the same conversation ID is theirs, in their
/// own space and in the group.
#[tokio::test]
async fn decision_arrival_of_a_colleagues_turn_proves_nothing() -> TestResult {
    let shop = Shop::new("proxiima_arrival_colleague").await?;
    let (spoken, thanks) = (("user", 3, FIFTEEN), ("user", 4, "Thanks."));
    let group = json!(shop.group.into_inner());
    let mut turn = stored(CONVERSATION, spoken);
    let decision = shop.decide(json!([said(CONVERSATION, spoken)])).await?;
    shop.colleague_calls("core_record_utterance", turn.clone())
        .await?;
    turn["space"] = group.clone();
    shop.colleague_calls("core_record_utterance", turn).await?;
    // The person's next turn looks for the sentence among all of them.
    shop.arrive(CONVERSATION, thanks).await?;
    assert_eq!(shop.proofs(&decision).await?, ["noted"]);
    // The colleague's turn at the same time is no piece of the person's.
    shop.arrive(CONVERSATION, spoken).await?;
    assert_eq!(shop.proofs(&decision).await?, ["proven"]);

    // Nor does a turn of the person that only the group holds.
    let decision = shop.decide(json!([said("codex/group", spoken)])).await?;
    let mut turn = stored("codex/group", spoken);
    turn["space"] = group;
    shop.call("core_record_utterance", turn).await?;
    shop.arrive("codex/group", thanks).await?;
    assert_eq!(shop.proofs(&decision).await?, ["noted"]);
    shop.env.shutdown().await;
    Ok(())
}

/// The words said again after the decision are not what it rests on.
#[tokio::test]
async fn decision_arrival_of_a_later_turn_proves_nothing() -> TestResult {
    let shop = Shop::new("proxiima_arrival_later").await?;
    let decision = shop
        .decide(json!([
            said(CONVERSATION, ("user", 3, FIFTEEN)),
            said(CONVERSATION, ("user", 0, "Hello."))
        ]))
        .await?;
    // A turn may be said up to five minutes after the server's clock, and
    // five minutes after the decision is the last that proves it.
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    let later = OffsetDateTime::now_utc() + time::Duration::seconds(5 * 60 - 1);
    let turn = |text: &str, at: String| {
        json!({"conversation_id": CONVERSATION, "speaker": "user", "text": text,
               "observed_at": at, "idempotency_key": text})
    };
    // The first turn is old and still proves its own sentence.
    let turns = json!({"turns": [turn("Hello.", "2026-03-02T09:00:00Z".into()),
                                 turn(FIFTEEN, later.format(&Rfc3339)?)]});
    shop.call("core_record_utterance_batch", turns).await?;
    assert_eq!(shop.proofs(&decision).await?, ["noted", "proven"]);
    let recorded_now = shop
        .decide(json!([said(CONVERSATION, ("user", 3, FIFTEEN))]))
        .await?;
    assert_eq!(shop.proofs(&recorded_now).await?, ["proven"]);
    shop.env.shutdown().await;
    Ok(())
}

/// The session that quotes cannot store its own proof afterwards.
#[tokio::test]
async fn decision_arrival_of_the_quoting_sessions_turn_proves_nothing() -> TestResult {
    let shop = Shop::new("proxiima_arrival_session").await?;
    let (agent, capture) = (shop.session(10), shop.session(11));
    let rests_on = json!([
        said(CONVERSATION, ("user", 1, FIFTEEN)),
        said(CONVERSATION, ("user", 2, QUEUE))
    ]);
    let decide = json!({"statement": SLOTS, "rests_on": rests_on});
    let made = shop
        .env
        .call_as_member(shop.person, &agent, DECIDE, decide)
        .await?;
    shop.turn_as(&agent, "user", 1, FIFTEEN).await?;
    shop.turn_as(&capture, "user", 2, QUEUE).await?;
    let why = shop.why(&handle_of(&made)?).await?;
    let items = &why["sentences"]["items"];
    assert_eq!(proofs(&why), ["noted", "proven"], "{why}");
    assert_eq!(items[0].get("recorded_apart"), None);
    assert_eq!(items[1]["recorded_apart"], true);
    shop.env.shutdown().await;
    Ok(())
}

impl Shop {
    /// A private correction of a decision the group holds, by the session `me`.
    async fn correct_as(&self, me: &ResolvedAuthz, rests_on: Value) -> TestResult<Value> {
        let earlier = self.call(DECIDE, json!({"statement": SLOTS})).await?;
        let earlier = handle_of(&earlier)?;
        self.share_as(&self.me, &earlier, vec![]).await?;
        let correction = json!({"statement": "Mine", "supersedes": earlier, "rests_on": rests_on});
        Ok(self
            .env
            .call_as_member(self.person, me, DECIDE, correction)
            .await?)
    }

    async fn share_as(
        &self,
        me: &ResolvedAuthz,
        decision: &str,
        give: Vec<String>,
    ) -> TestResult<Value> {
        let share = json!({"action": "share", "decision": decision, "give": give,
                           "to": self.group.into_inner()});
        Ok(self
            .env
            .call_as_member(self.person, me, "core_share", share)
            .await?)
    }
}

/// A shared correction joins the group's decision and its own version is
/// erased. Its turn proves the same whether it is stored before or after, and
/// the quoting session's own turn proves nothing in either order, whichever
/// session shared.
// `Causa.Decisions.sharing_first_changes_no_proof`.
#[tokio::test]
async fn decision_arrival_after_a_correction_joined_proves_the_same() -> TestResult {
    let shop = Shop::new("proxiima_arrival_joined").await?;
    let (quoting, sharing, capture) = (shop.session(10), shop.session(11), shop.session(12));
    for (number, shares, turn_first) in [
        (0, &quoting, true),
        (1, &quoting, false),
        (2, &sharing, true),
        (3, &sharing, false),
    ] {
        let conversation = format!("codex/{number}");
        let (own, other) = (("user", 1, FIFTEEN), ("user", 2, QUEUE));
        let made = shop
            .correct_as(
                &quoting,
                json!([said(&conversation, own), said(&conversation, other)]),
            )
            .await?;
        let private = handle_of(&made)?;
        let arrive = async || -> TestResult {
            for (session, turn) in [(&quoting, own), (&capture, other)] {
                let turn = stored(&conversation, turn);
                shop.env
                    .call_as_member(shop.person, session, "core_record_utterance", turn)
                    .await?;
            }
            Ok(())
        };
        if turn_first {
            arrive().await?;
        }
        let give = vec![slot(&made, 0), slot(&made, 1)];
        let joined = handle_of(&shop.share_as(shares, &private, give).await?)?;
        assert_ne!(joined, private);
        assert!(shop.why(&private).await.is_err(), "the version is erased");
        if !turn_first {
            assert_eq!(shop.proofs(&joined).await?, ["noted", "noted"]);
            arrive().await?;
        }
        for why in [shop.why(&joined).await?, shop.colleague_why(&joined).await?] {
            assert_eq!(proofs(&why), ["noted", "proven"], "{number}: {why}");
            let proven = &why["sentences"]["items"][1];
            assert_eq!(proven["said_at"], "2026-03-02T09:02:00Z");
            assert_eq!(proven["recorded_apart"], true);
        }
    }
    shop.env.shutdown().await;
    Ok(())
}

/// The five minutes count from the decision that noted the sentence, not from
/// the share.
#[tokio::test]
async fn decision_arrival_counts_the_time_from_before_the_share() -> TestResult {
    let shop = Shop::new("proxiima_arrival_shared_later").await?;
    let rests_on = json!([
        said(CONVERSATION, ("user", 1, FIFTEEN)),
        said(CONVERSATION, ("user", 2, QUEUE))
    ]);
    let made = shop.correct_as(&shop.me, rests_on).await?;
    let private = handle_of(&made)?;
    let last = MemoryId::new(Uuid::parse_str(&private)?).created_at() + time::Duration::minutes(5);
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    let give = vec![slot(&made, 0), slot(&made, 1)];
    let joined = handle_of(&shop.share_as(&shop.me, &private, give).await?)?;
    for (text, late) in [(FIFTEEN, -1), (QUEUE, 1)] {
        let said = (last + time::Duration::seconds(late)).format(&Rfc3339)?;
        let turn = json!({"conversation_id": CONVERSATION, "speaker": "user", "text": text,
                          "observed_at": said, "idempotency_key": text});
        shop.call("core_record_utterance", turn).await?;
    }
    assert_eq!(shop.proofs(&joined).await?, ["proven", "noted"]);
    shop.env.shutdown().await;
    Ok(())
}

/// A turn proves the person's sentence also when they read its version no
/// more: they forgot it, or left the group that holds it.
#[tokio::test]
async fn decision_arrival_needs_no_version_the_person_reads() -> TestResult {
    let shop = Shop::new("proxiima_arrival_unread").await?;
    for case in ["forgotten", "left"] {
        let spoken = ("user", 3, FIFTEEN);
        let made = shop
            .call(
                DECIDE,
                json!({"statement": SLOTS, "rests_on": [said(case, spoken)]}),
            )
            .await?;
        let decision = handle_of(&made)?;
        let mut me = shop.me.clone();
        if case == "forgotten" {
            shop.call("core_forget", json!({"memory": decision}))
                .await?;
        } else {
            shop.share_as(&shop.me, &decision, vec![slot(&made, 0)])
                .await?;
            shop.env.revoke(&shop.me).await?;
            me = space_authz(shop.person, vec![], Role::viewer());
        }
        assert!(
            shop.env
                .read_as_member(
                    shop.person,
                    &me,
                    &format!("proxiima://memory/{decision}/why")
                )
                .await
                .is_err()
        );
        shop.env
            .call_as_member(
                shop.person,
                &me,
                "core_record_utterance",
                stored(case, spoken),
            )
            .await?;
        let admin = shop.env.admin().await?;
        let proofs: (String, String) = sqlx::query_as(
            "SELECT o.proof, s.proof FROM proxiima_core.decision_sentence_original o
               JOIN proxiima_core.decision_sentence s USING (t, slot) WHERE slot = $1",
        )
        .bind(Uuid::parse_str(&slot(&made, 0))?)
        .fetch_one(&admin)
        .await?;
        admin.close().await;
        assert_eq!(proofs, ("proven".into(), "proven".into()), "{case}");
    }
    shop.env.shutdown().await;
    Ok(())
}

/// The sayer reads the proof of a sentence the group was not given, and the
/// group reads what it read before. A row the group was given gets the proof.
#[tokio::test]
async fn decision_arrival_tells_a_group_only_what_it_was_given() -> TestResult {
    let shop = Shop::new("proxiima_arrival_group").await?;
    let rests_on = json!([
        said(CONVERSATION, ("user", 1, FIFTEEN)),
        said(CONVERSATION, ("user", 2, QUEUE))
    ]);
    let made = shop
        .call(DECIDE, json!({"statement": SLOTS, "rests_on": rests_on}))
        .await?;
    let decision = handle_of(&made)?;
    let shared = json!({"action": "share", "decision": decision, "give": [slot(&made, 1)],
                        "to": shop.group.into_inner()});
    shop.call("core_share", shared).await?;
    let seen = async || -> TestResult<(Value, String, String)> {
        Ok((
            shop.colleague_why(&decision).await?,
            shop.rows(shop.group).await?,
            shop.rows_under_policies(&shop.theirs).await?,
        ))
    };
    let before = seen().await?;
    assert_eq!(texts(&before.0), [QUEUE]);
    assert_eq!(proofs(&before.0), ["noted"]);
    shop.arrive(CONVERSATION, ("user", 1, FIFTEEN)).await?;
    assert_eq!(seen().await?, before);
    assert_eq!(shop.proofs(&decision).await?, ["proven", "noted"]);

    shop.arrive(CONVERSATION, ("user", 2, QUEUE)).await?;
    let given = shop.colleague_why(&decision).await?;
    assert_eq!(proofs(&given), ["proven"], "{given}");
    assert_eq!(texts(&given), [QUEUE]);
    let item = &given["sentences"]["items"][0];
    assert_eq!(item["said_at"], "2026-03-02T09:02:00Z");
    assert_eq!(item["tool"], "codex");
    assert_eq!(item.get("turn"), None);
    shop.env.shutdown().await;
    Ok(())
}

/// A sentence deleted with its conversation stays empty when a turn of that
/// conversation is stored again.
#[tokio::test]
async fn decision_arrival_leaves_a_deleted_sentence_empty() -> TestResult {
    let shop = Shop::new("proxiima_arrival_deleted").await?;
    let spoken = ("user", 3, FIFTEEN);
    shop.arrive(CONVERSATION, ("agent", 1, "Hello.")).await?;
    let decision = shop.decide(json!([said(CONVERSATION, spoken)])).await?;
    shop.erase(shop.person, conversation(CONVERSATION), DELETED)
        .await?;
    let state = async || -> TestResult<(Value, String)> {
        Ok((shop.why(&decision).await?, shop.rows(shop.person).await?))
    };
    let before = state().await?;
    assert!(!before.1.contains(FIFTEEN), "{}", before.1);
    let kept = "SELECT count(noted_by) FROM proxiima_core.decision_sentence_original";
    assert_eq!(shop.count(kept).await?, 0, "who noted a deleted sentence");
    shop.arrive(CONVERSATION, spoken).await?;
    assert_eq!(state().await?, before);
    shop.env.shutdown().await;
    Ok(())
}

/// A sentence that is emptied between the lookup and the proof stays empty,
/// and the turn is stored.
#[tokio::test]
async fn decision_arrival_looks_again_at_the_sentence_it_proves() -> TestResult {
    let shop = Shop::new("proxiima_arrival_emptied").await?;
    let spoken = ("user", 3, FIFTEEN);
    let made = shop
        .call(
            DECIDE,
            json!({"statement": SLOTS, "rests_on": [said(CONVERSATION, spoken)]}),
        )
        .await?;
    let admin = shop.env.admin().await?;
    let mut emptying = admin.begin().await?;
    for statement in EMPTIED {
        sqlx::query(statement)
            .bind(Uuid::parse_str(&slot(&made, 0))?)
            .execute(&mut *emptying)
            .await?;
    }
    let (stored, emptied) = tokio::join!(shop.arrive(CONVERSATION, spoken), async {
        wait_for_lock_waiters(&admin, 1).await;
        emptying.commit().await
    });
    stored?;
    emptied?;
    let marks: Vec<(Option<String>, Option<String>, Option<Uuid>)> = sqlx::query_as(
        "SELECT o.proof, s.proof, o.turn
           FROM proxiima_core.decision_sentence_original o
           JOIN proxiima_core.decision_sentence s USING (t, slot)",
    )
    .fetch_all(&admin)
    .await?;
    admin.close().await;
    assert_eq!(marks, [(None, None, None)]);
    shop.env.shutdown().await;
    Ok(())
}

/// The person deletes the conversation while a turn of it arrives. Either may
/// come first, neither fails, and no word of the sentence is left.
// `Causa.Decisions.no_word_comes_back_in_either_order`.
#[tokio::test]
async fn decision_arrival_beside_a_deletion_brings_no_word_back() -> TestResult {
    let spoken = ("user", 3, FIFTEEN);
    for deletion_first in [true, false] {
        let shop = Shop::new("proxiima_arrival_beside").await?;
        shop.arrive(CONVERSATION, ("agent", 1, "Hello.")).await?;
        let decision = shop.decide(json!([said(CONVERSATION, spoken)])).await?;
        let admin = shop.env.admin().await?;
        if deletion_first {
            let mut open = shop
                .env
                .engine()
                .system_unit_of_work(shop.env.system_authority())?;
            open.erase_conversation_turns(
                shop.person,
                conversation(CONVERSATION),
                DELETED,
                EraseMode::Erase,
            )
            .await?;
            let (stored, erased) = tokio::join!(shop.arrive(CONVERSATION, spoken), async {
                wait_for_lock_waiters(&admin, 1).await;
                open.commit().await
            });
            stored?;
            erased?;
        } else {
            // The turn has the original and waits for the row beside it.
            let mut holding = admin.begin().await?;
            sqlx::query("SELECT 1 FROM proxiima_core.decision_sentence FOR UPDATE")
                .execute(&mut *holding)
                .await?;
            let (stored, erased, released) = tokio::join!(
                shop.arrive(CONVERSATION, spoken),
                async {
                    wait_for_lock_waiters(&admin, 1).await;
                    shop.erase(shop.person, conversation(CONVERSATION), DELETED)
                        .await
                },
                async {
                    wait_for_lock_waiters(&admin, 2).await;
                    holding.commit().await
                }
            );
            stored?;
            erased?;
            released?;
        }
        admin.close().await;
        let left = shop.rows(shop.person).await?;
        assert!(!left.contains(FIFTEEN), "{deletion_first}: {left}");
        let why = shop.why(&decision).await?;
        assert_eq!(why["sentences"]["items"][0].get("text"), None, "{why}");
        // The turn itself stands only where it came after the deletion.
        let turns = shop
            .count("SELECT count(*) FROM proxiima_core.utterance_v1")
            .await?;
        assert_eq!(turns, i64::from(deletion_first));
        shop.env.shutdown().await;
    }
    Ok(())
}
