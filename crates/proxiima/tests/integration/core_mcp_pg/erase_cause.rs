//! What becomes of a decision's sentences when the host erases the turns they
//! were said in (`Proxiima.Decisions.erasePage`).

use proxiima::spiice::{
    EraseMode, MAX_ERASE_SERIES_PER_CALL, MAX_ERASE_VERSIONS_PER_CALL, SeriesEraseError,
    SeriesEraseReceipt, SeriesEraseRefusalKind, SeriesSelection, SidecarAtom,
};
use proxiima_core::{
    EraseCause, GIVEN_WORDS_PAGE, GivenWords, GivenWordsTaken, MemoryId, SchemaId, SeriesHandle,
    SharedDecision, UtteranceV1,
};

use super::*;

pub(in super::super) const DELETED: EraseCause = EraseCause::PersonDeleted {
    given: GivenWords::Leave,
};
pub(in super::super) const TAKEN_BACK: EraseCause = EraseCause::PersonDeleted {
    given: GivenWords::TakeBack,
};
const QUESTION: &str = "Should the library stay open until 17:00?";

pub(in super::super) fn conversation(id: &str) -> SeriesSelection {
    SeriesSelection::SidecarEquals {
        schema: SchemaId::new(UtteranceV1::SCHEMA_ID.into()),
        predicates: vec![("conversation_id".into(), SidecarAtom::Text(id.into()))],
    }
}

fn said_before_now() -> SeriesSelection {
    SeriesSelection::ConversationTurnsBefore {
        cutoff: time::OffsetDateTime::now_utc(),
        kept_conversations: Vec::new(),
    }
}

fn ids(turns: &[&str]) -> SeriesSelection {
    SeriesSelection::Ids(turns.iter().map(|turn| memory(turn)).collect())
}

pub(in super::super) fn memory(handle: &str) -> MemoryId {
    MemoryId::new(Uuid::parse_str(handle).expect("a memory id"))
}

pub(in super::super) fn assert_given_words_remain(
    erased: Result<SeriesEraseReceipt, SeriesEraseError>,
    named: &[&str],
) {
    match erased {
        Err(SeriesEraseError::Refused(refusal)) => {
            assert_eq!(refusal.kind, SeriesEraseRefusalKind::GivenWordsRemain);
            assert!(refusal.to_string().contains("given_words_remain"));
            let named: Vec<String> = named.iter().map(|t| format!("t={t}")).collect();
            assert_eq!(refusal.offending, named);
        }
        other => panic!("words another space holds refuse the page: {other:?}"),
    }
}

impl Shop {
    /// The host's own call: one page, committed.
    pub(in super::super) async fn erase(
        &self,
        owner: OwnerId,
        selection: SeriesSelection,
        cause: EraseCause,
    ) -> Result<SeriesEraseReceipt, SeriesEraseError> {
        let mut unit = self
            .env
            .engine()
            .system_unit_of_work(self.env.system_authority())?;
        let receipt = unit
            .erase_conversation_turns(owner, selection, cause, EraseMode::Erase)
            .await?;
        unit.commit().await?;
        Ok(receipt)
    }

    pub(in super::super) async fn given_words(
        &self,
        selection: SeriesSelection,
    ) -> TestResult<Vec<SharedDecision>> {
        let mut decisions = Vec::new();
        let mut after = None;
        loop {
            let page = self
                .env
                .engine()
                .given_words_of(self.env.system_authority(), self.person, &selection, after)
                .await?;
            assert!(page.decisions.len() <= GIVEN_WORDS_PAGE);
            decisions.extend(page.decisions);
            after = page.next;
            if after.is_none() {
                return Ok(decisions);
            }
        }
    }

    /// The host's own call: one page of the take back.
    pub(in super::super) async fn take_back_words(
        &self,
        selection: SeriesSelection,
    ) -> TestResult<GivenWordsTaken> {
        Ok(self
            .env
            .engine()
            .take_back_given_words(self.env.system_authority(), self.person, &selection)
            .await?)
    }

    /// Neither the read nor the take back answers the authority of another
    /// engine, and neither takes more ids than an erase does.
    async fn refuses_what_the_host_did_not_ask(&self) -> TestResult {
        let (_, foreign) = proxiima_core::Engine::new_with_system_authority_or_panic_for_tests(
            proxiima_core::SpiiceRegistry::new().freeze_or_panic_for_tests(),
            proxiima_core::StoragePorts::rejecting_for_tests(),
        );
        let too_many = SeriesSelection::Ids(
            (0..=MAX_ERASE_VERSIONS_PER_CALL)
                .map(|_| MemoryId::new(Uuid::now_v7()))
                .collect(),
        );
        let (engine, own) = (self.env.engine(), self.env.system_authority());
        let whole = conversation(CONVERSATION);
        for (authority, selection) in [(&foreign, &whole), (own, &too_many)] {
            let read = engine
                .given_words_of(authority, self.person, selection, None)
                .await
                .map(|page| page.decisions.len());
            let taken = engine
                .take_back_given_words(authority, self.person, selection)
                .await
                .map(|taken| taken.sentences);
            for refused in [read, taken] {
                match refused {
                    Err(SeriesEraseError::Protocol(error)) if selection == &whole => {
                        assert_eq!(error.code, proxiima_core::ErrorCode::Forbidden);
                    }
                    Err(SeriesEraseError::Refused(refusal)) if selection == &too_many => {
                        assert_eq!(refusal.kind, SeriesEraseRefusalKind::OverCap);
                    }
                    other => panic!("not refused: {other:?}"),
                }
            }
        }
        Ok(())
    }

    /// One sentence more decisions than a page takes, each given to the group.
    async fn given_beyond_a_page(&self) -> TestResult<Vec<MemoryId>> {
        let (mut slots, mut decisions) = (Vec::new(), Vec::new());
        for at in 0..=GIVEN_WORDS_PAGE {
            let made = self
                .noted(
                    CONVERSATION,
                    &format!("Decision {at}"),
                    &format!("Reason {at}."),
                )
                .await?;
            let decision = handle_of(&made)?;
            self.give_to_group(&decision).await?;
            slots.push(slot(&made, 0));
            decisions.push(memory(&decision));
        }
        self.give_words(&slots).await?;
        decisions.sort_unstable_by_key(|handle| handle.into_inner());
        Ok(decisions)
    }

    /// Who holds the words of the sentence `slot`, as
    /// `Proxiima.Decisions.WordsHeldBy` names it.
    async fn held_by(&self, slot: &str) -> TestResult<&'static str> {
        let admin = self.env.admin().await?;
        let held: (bool, bool) = sqlx::query_as(
            "SELECT o.words IS NOT NULL, s.words IS NOT NULL
               FROM proxiima_core.decision_sentence s
               JOIN proxiima_core.decision_sentence_original o USING (t, slot)
              WHERE slot = $1",
        )
        .bind(Uuid::parse_str(slot)?)
        .fetch_one(&admin)
        .await?;
        admin.close().await;
        Ok(match held {
            (true, true) => "both",
            (true, false) => "person",
            (false, true) => "group",
            (false, false) => "nobody",
        })
    }

    /// The place the person's own row of the sentence `slot` has, if any.
    async fn place_of(&self, slot: &str) -> TestResult<Option<String>> {
        let admin = self.env.admin().await?;
        let place = sqlx::query_scalar(
            "SELECT encode(place, 'hex') FROM proxiima_core.decision_sentence_original
              WHERE slot = $1",
        )
        .bind(Uuid::parse_str(slot)?)
        .fetch_one(&admin)
        .await?;
        admin.close().await;
        Ok(place)
    }

    /// The places of the sentences `slots`, in their order.
    async fn places_of(&self, slots: &[String]) -> TestResult<Vec<Option<String>>> {
        let mut places = Vec::new();
        for slot in slots {
            places.push(self.place_of(slot).await?);
        }
        Ok(places)
    }

    /// Give the group the sentences `slots` of a decision it holds, one call
    /// of the person each, by the newest version that lists it.
    async fn give_words(&self, slots: &[String]) -> TestResult {
        let admin = self.env.admin().await?;
        for slot in slots {
            let decision: Uuid = sqlx::query_scalar(
                "SELECT max(d.t::text)::uuid FROM proxiima_core.decision_statement d
                      WHERE d.sentences @> ARRAY[$1::uuid]",
            )
            .bind(Uuid::parse_str(slot)?)
            .fetch_one(&admin)
            .await?;
            let give = json!({"action": "give", "decision": decision, "sentence": slot});
            let given = self.call("core_share", give).await?;
            assert_eq!(given["changed"], true, "{given}");
        }
        admin.close().await;
        Ok(())
    }

    /// Let `first` write `decision` up to its search text, which stands behind
    /// every lock of a share, and hold it there until `second` waits for it.
    pub(in super::super) async fn one_after_the_other<A, B>(
        &self,
        decision: &str,
        first: impl Future<Output = A>,
        second: impl Future<Output = B>,
    ) -> TestResult<(A, B)> {
        let row = "SELECT 1 FROM proxiima_core.decision_v1 WHERE t = $1 FOR UPDATE";
        self.behind(row, decision, first, second).await
    }

    /// Let `first` run up to `row` of `memory`, which this holds, and stay
    /// there until `second` waits for it.
    pub(in super::super) async fn behind<A, B>(
        &self,
        row: &'static str,
        memory: &str,
        first: impl Future<Output = A>,
        second: impl Future<Output = B>,
    ) -> TestResult<(A, B)> {
        let admin = self.env.admin().await?;
        let mut held = admin.begin().await?;
        sqlx::query(row)
            .bind(Uuid::parse_str(memory)?)
            .execute(&mut *held)
            .await?;
        let second = async {
            self.waiting(1).await;
            second.await
        };
        let release = async {
            self.waiting(2).await;
            held.rollback().await.expect("the row is free");
        };
        let (first, second, ()) = tokio::join!(first, second, release);
        admin.close().await;
        Ok((first, second))
    }

    /// Come back when `sessions` of this database wait for a lock.
    pub(in super::super) async fn waiting(&self, sessions: i64) {
        let waits = async {
            let admin = self.env.admin().await.expect("the store");
            while sqlx::query_scalar::<_, i64>(
                "SELECT count(DISTINCT a.pid) FROM pg_locks l JOIN pg_stat_activity a USING (pid)
                  WHERE a.datname = current_database() AND NOT l.granted",
            )
            .fetch_one(&admin)
            .await
            .expect("the lock view")
                < sessions
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            admin.close().await;
        };
        tokio::time::timeout(std::time::Duration::from_secs(4), waits)
            .await
            .unwrap_or_else(|_| panic!("{sessions} sessions wait"));
    }

    /// Every row the store keeps of decisions, as text.
    async fn decision_rows(&self) -> TestResult<Vec<String>> {
        let admin = self.env.admin().await?;
        let rows = sqlx::query_scalar(
            "SELECT to_jsonb(s)::text FROM proxiima_core.decision_sentence s
             UNION ALL SELECT to_jsonb(o)::text FROM proxiima_core.decision_sentence_original o
             UNION ALL SELECT to_jsonb(d)::text FROM proxiima_core.decision_v1 d
             UNION ALL SELECT to_jsonb(g)::text FROM proxiima_core.decision_statement g
             UNION ALL SELECT to_jsonb(p)::text FROM proxiima_core.projection p
                        WHERE p.schema_id = 'core/decision-v1'
             ORDER BY 1",
        )
        .fetch_all(&admin)
        .await?;
        admin.close().await;
        Ok(rows)
    }

    /// The tables that hold `needle` in any row, bytes included. The tables
    /// come from the catalog, so a copy in a place nobody listed is found.
    pub(in super::super) async fn tables_with(&self, needle: &str) -> TestResult<Vec<String>> {
        let admin = self.env.admin().await?;
        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT n.nspname || '.' || c.relname
               FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
              WHERE n.nspname = 'proxiima_core' AND c.relkind = 'r' ORDER BY 1",
        )
        .fetch_all(&admin)
        .await?;
        let mut holding = Vec::new();
        for table in tables {
            let mut sql = proxiima_core::SqlText::new("SELECT EXISTS (SELECT 1 FROM ");
            sql.push_ident(&proxiima_core::PgIdent::table(&table)?)
                .push(
                    " AS stored WHERE strpos(stored::text, $1) > 0
                     OR strpos(stored::text, encode(convert_to($1, 'UTF8'), 'hex')) > 0)",
                );
            if sqlx::query_scalar(sql)
                .bind(needle)
                .fetch_one(&admin)
                .await?
            {
                holding.push(table);
            }
        }
        admin.close().await;
        Ok(holding)
    }

    /// A decision with one noted sentence of `conversation`.
    async fn noted(&self, conversation: &str, statement: &str, words: &str) -> TestResult<Value> {
        self.call(
            DECIDE,
            json!({"statement": statement, "rests_on": [
                {"said": words, "speaker": "person", "conversation_id": conversation}]}),
        )
        .await
    }
}

/// `Proxiima.Decisions.ageing_out_keeps_every_sentence`: the same selection
/// erases the same turns for either cause, and the cause alone says what the
/// decision keeps. A sentence whose turn aged out goes when the person deletes
/// the conversation later (`Proxiima.Decisions.an_aged_out_turn_leaves_no_sentence_behind`).
#[tokio::test]
async fn erase_cause_decides_what_a_decision_keeps() -> TestResult {
    let shop = Shop::new("proxiima_erase_cause").await?;
    let (made, _) = shop.slots().await?;
    let decision = handle_of(&made)?;
    let before = shop.decision_rows().await?;

    let aged = shop
        .erase(shop.person, conversation(CONVERSATION), EraseCause::Aged)
        .await?;
    assert_eq!(aged.versions_erased, 1);
    assert_eq!(shop.decision_rows().await?, before);
    let why = shop.why(&decision).await?;
    assert_eq!(texts(&why), [QUEUE, FIFTEEN]);
    assert_eq!(why["sentences"]["items"][0]["turn_stored"], false);

    let deleted = shop
        .erase(shop.person, conversation(CONVERSATION), DELETED)
        .await?;
    assert_eq!(deleted.versions_erased, 0);
    let why = shop.why(&decision).await?;
    assert_eq!(texts(&why), Vec::<&str>::new());
    assert_eq!(why["sentences"]["deleted"], 2);
    assert_eq!(why["decision"]["statement"], SLOTS);
    shop.env.shutdown().await;
    Ok(())
}

/// The read of a conversation shows no trace of an erased turn, whichever the
/// cause: not among the turns, not in the paging, not at a cursor or a start
/// that names it. A conversation without a turn left reads as one nobody ever
/// recorded.
#[tokio::test]
async fn erase_cause_leaves_nothing_in_the_conversation_read() -> TestResult {
    let shop = Shop::new("proxiima_erase_cause_read_in_order").await?;
    let read = async |query: String| {
        shop.env
            .read_as_member(
                shop.person,
                &shop.me,
                &format!("proxiima://conversation?{query}"),
            )
            .await
    };
    let whole = || format!("id={}", CONVERSATION.replace('/', "%2F"));
    let never_recorded = read(whole()).await?;
    assert_eq!(never_recorded["turns"], json!([]));
    for (minute, cause) in [(0, EraseCause::Aged), (10, DELETED)] {
        let mut said = Vec::new();
        for (at, text) in ["One.", QUEUE, "Three.", "Four."].into_iter().enumerate() {
            let minute = minute + u8::try_from(at)?;
            said.push(shop.turn("user", minute, text).await?);
        }
        let made = shop
            .call(
                DECIDE,
                json!({"statement": SLOTS, "rests_on": [
                    {"turn": said[1], "anchor": "forty people"}]}),
            )
            .await?;
        let decision = handle_of(&made)?;
        let page = read(format!("{}&limit=2", whole())).await?;
        assert_eq!(page["has_more"], true);
        let cursor = page["next_cursor"].as_str().ok_or("a cursor")?;

        shop.erase(shop.person, ids(&[&said[1], &said[3]]), cause)
            .await?;

        let left = |page: &Value| -> Vec<Value> {
            page["turns"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|turn| turn["memory"].clone())
                .collect()
        };
        let page = read(format!("{}&limit=2", whole())).await?;
        assert_eq!(left(&page), [&*said[0], &*said[2]], "{cause:?}");
        assert_eq!(page["has_more"], false, "{cause:?}");
        assert_eq!(page["next_cursor"], Value::Null, "{cause:?}");
        for gone in [&said[1], &said[3], "forty people", "Four."] {
            assert!(!page.to_string().contains(gone), "{cause:?}: {gone}");
        }
        // The cursor was made at the erased second turn.
        let page = read(format!("{}&limit=2&cursor={cursor}", whole())).await?;
        assert_eq!(left(&page), [&*said[2]], "{cause:?}");
        // An id this store could have given out and never did.
        let nobodys = Uuid::from_u128(Uuid::parse_str(&said[1])?.as_u128() ^ 1).to_string();
        let refusal = async |turn: &str| -> TestResult<String> {
            let refused = read(format!("from={turn}"))
                .await
                .expect_err("no turn to start at");
            Ok(refused.to_string().replace(turn, "it"))
        };
        assert_eq!(
            refusal(&said[1]).await?,
            refusal(&nobodys).await?,
            "{cause:?}"
        );
        let why = shop.why(&decision).await?;
        if cause == EraseCause::Aged {
            assert_eq!(texts(&why), [QUEUE]);
            assert_eq!(why["sentences"]["items"][0]["turn_stored"], false);
        } else {
            assert_eq!(texts(&why), Vec::<&str>::new());
        }

        shop.erase(shop.person, conversation(CONVERSATION), cause)
            .await?;
        assert_eq!(read(whole()).await?, never_recorded, "{cause:?}");
    }
    shop.env.shutdown().await;
    Ok(())
}

/// `Proxiima.Decisions.a_deleted_conversation_leaves_no_word`: no table holds
/// a word, for no version, a forgotten one included, and no search finds the
/// decision by them. The decision stays with its statement, its person reads
/// how many sentences they deleted, and a sentence of another conversation
/// stays and is still found.
#[tokio::test]
async fn erase_cause_deletion_leaves_no_word_in_any_version() -> TestResult {
    let shop = Shop::new("proxiima_erase_cause_versions").await?;
    let (made, turn) = shop.slots().await?;
    let first = handle_of(&made)?;
    let elsewhere = "Nobody waits longer than a song.";
    let second = handle_of(
        &shop
            .call(
                DECIDE,
                json!({"statement": "Pickup slots are 20 minutes", "supersedes": first,
                       "rests_on": [{"said": elsewhere, "speaker": "person",
                                     "conversation_id": "codex/other"}]}),
            )
            .await?,
    )?;
    shop.call("core_forget", json!({"memory": first})).await?;
    let me = (shop.person, &shop.me);
    assert_eq!(
        shop.found(me, "forty people").await?,
        std::slice::from_ref(&second)
    );

    let erased = shop
        .erase(shop.person, conversation(CONVERSATION), DELETED)
        .await?;

    assert_eq!(erased.versions, [memory(&turn)]);
    for gone in ["forty people", FIFTEEN, &turn, CONVERSATION] {
        let witness: &[&str] = if gone == turn {
            &["proxiima_core.erased_pin_target"]
        } else {
            &[]
        };
        assert_eq!(shop.tables_with(gone).await?, witness, "{gone}");
    }
    assert_eq!(shop.found(me, "forty people").await?, Vec::<String>::new());
    assert_eq!(
        shop.found(me, "longer than a song").await?,
        std::slice::from_ref(&second)
    );
    let why = shop.why(&second).await?;
    assert_eq!(texts(&why), [elsewhere]);
    assert_eq!(why["sentences"]["deleted"], 2);
    assert_eq!(why["sentences"]["not_readable"], 0);

    // A restored version brings back no word either.
    shop.call("core_restore", json!({"memory": first})).await?;
    assert_eq!(shop.found(me, "forty people").await?, Vec::<String>::new());
    let why = shop.why(&first).await?;
    assert_eq!(why["decision"]["statement"], SLOTS);
    assert_eq!(why["sentences"]["deleted"], 2);
    shop.env.shutdown().await;
    Ok(())
}

/// `Proxiima.Decisions.a_proven_sentence_follows_its_turn` and
/// `Proxiima.Decisions.a_noted_sentence_goes_below_the_bound`: a selection that
/// names turns, an age, or some turns of a conversation takes the sentences of
/// those turns. Only the whole conversation takes the noted ones, also where
/// none of its turns was ever stored. A sentence noted without a conversation
/// belongs to none, so no deletion of one takes it.
#[tokio::test]
async fn erase_cause_a_noted_sentence_goes_with_its_conversation() -> TestResult {
    let shop = Shop::new("proxiima_erase_cause_noted").await?;
    let some_turns = SeriesSelection::SidecarEquals {
        schema: SchemaId::new(UtteranceV1::SCHEMA_ID.into()),
        predicates: vec![
            (
                "conversation_id".into(),
                SidecarAtom::Text(CONVERSATION.into()),
            ),
            ("speaker".into(), SidecarAtom::Text("user".into())),
        ],
    };
    for (minute, selection) in [None, Some(said_before_now()), Some(some_turns)]
        .into_iter()
        .enumerate()
    {
        let minute = u8::try_from(minute)? + 10;
        let turn = shop.turn("user", minute, QUEUE).await?;
        let made = shop
            .call(
                DECIDE,
                json!({"statement": SLOTS, "rests_on": [
                    {"turn": turn, "anchor": "forty people"},
                    {"said": FIFTEEN, "speaker": "person", "conversation_id": CONVERSATION}]}),
            )
            .await?;
        assert_eq!(made["sentences"][0]["proof"], "proven");
        let selection = selection.unwrap_or_else(|| ids(&[&turn]));
        let page = shop.erase(shop.person, selection.clone(), DELETED).await?;
        assert_eq!(page.versions, [memory(&turn)], "{selection:?}");
        let why = shop.why(&handle_of(&made)?).await?;
        assert_eq!(texts(&why), [FIFTEEN], "{selection:?}");
        assert_eq!(why["sentences"]["deleted"], 1, "{selection:?}");
    }

    let bare = "Nobody said where.";
    shop.call(
        DECIDE,
        json!({"statement": SLOTS, "rests_on": [{"said": bare, "speaker": "person"}]}),
    )
    .await?;
    for blank in ["", " \t"] {
        let refused = shop.noted(blank, SLOTS, "Make it 25.").await;
        let refused = refused.expect_err("a blank conversation").to_string();
        assert!(
            refused.contains("conversation_id must be non-empty"),
            "{refused}"
        );
    }
    // The id is read as a turn's is, so white space around it hides nothing.
    let unsent = handle_of(&shop.noted(" codex/unsent ", SLOTS, "Make it 20.").await?)?;
    let page = shop
        .erase(shop.person, conversation("codex/unsent"), DELETED)
        .await?;
    assert_eq!((page.versions_erased, page.more_remaining), (0, false));
    assert_eq!(shop.why(&unsent).await?["sentences"]["deleted"], 1);
    assert_eq!(shop.tables_with("Make it 20.").await?, Vec::<String>::new());
    assert_eq!(shop.tables_with("Make it 25.").await?, Vec::<String>::new());
    assert!(!shop.tables_with(bare).await?.is_empty());
    assert!(
        !shop.tables_with(FIFTEEN).await?.is_empty(),
        "another conversation"
    );
    shop.env.shutdown().await;
    Ok(())
}

/// A sentence that was read in a turn which does not prove it is a noted one:
/// it stays when that turn alone is erased, and goes with its conversation
/// (`Proxiima.Decisions.a_noted_sentence_goes_below_the_bound`).
#[tokio::test]
async fn erase_cause_a_noted_sentence_does_not_go_with_the_turn_it_was_read_in() -> TestResult {
    let shop = Shop::new("proxiima_erase_cause_read_in").await?;
    let piece = "One half of a longer message.";
    let turn = shop.turn("user", 1, piece).await?;
    // A second turn of the same time makes the first one a piece.
    shop.call(
        "core_record_utterance",
        json!({"conversation_id": CONVERSATION, "speaker": "user", "text": "And the rest.",
               "observed_at": "2026-03-02T09:01:00Z", "idempotency_key": "the-rest"}),
    )
    .await?;
    let made = shop
        .call(
            DECIDE,
            json!({"statement": SLOTS, "rests_on": [{"turn": turn, "anchor": "One half"}]}),
        )
        .await?;
    assert_eq!(made["sentences"][0]["proof"], "noted", "{made}");
    let decision = handle_of(&made)?;
    shop.erase(shop.person, ids(&[&turn]), DELETED).await?;
    assert_eq!(texts(&shop.why(&decision).await?), [piece]);
    shop.erase(shop.person, conversation(CONVERSATION), DELETED)
        .await?;
    assert_eq!(shop.tables_with(piece).await?, Vec::<String>::new());
    shop.env.shutdown().await;
    Ok(())
}

/// `Proxiima.Decisions.a_cleared_question_clears_its_answers`: a long
/// conversation is erased in pages, the question's turn on the first and the
/// answer's on the last. Between them nobody reads the answer. The other way
/// round the question stays until its own turn goes.
#[tokio::test]
async fn erase_cause_an_answer_goes_with_its_question_across_pages() -> TestResult {
    let shop = Shop::new("proxiima_erase_cause_answer").await?;
    let exchange = async |minute: u8| -> TestResult<(String, String, String)> {
        let asked = shop.turn("agent", minute, QUESTION).await?;
        if minute == 1 {
            let filler: Vec<_> = (0..MAX_ERASE_SERIES_PER_CALL)
                .map(|at| {
                    json!({"conversation_id": CONVERSATION, "text": format!("Line {at}."),
                           "speaker": "agent",
                           "observed_at": format!("2026-03-01T10:{:02}:{:02}Z", at / 60, at % 60),
                           "idempotency_key": format!("filler-{at}")})
                })
                .collect();
            for turns in filler.chunks(20) {
                shop.call("core_record_utterance_batch", json!({"turns": turns}))
                    .await?;
            }
        }
        let answered = shop.turn("user", minute + 1, "Yes.").await?;
        let made = shop
            .call(
                DECIDE,
                json!({"statement": format!("Open until 17:00, {minute}"), "rests_on": [
                    {"turn": asked, "anchor": "until 17:00"},
                    {"turn": answered, "anchor": "Yes", "answers": 0}]}),
            )
            .await?;
        assert_eq!(made["sentences"][1]["proof"], "proven", "{made}");
        Ok((asked, answered, handle_of(&made)?))
    };

    let (asked, answered, decision) = exchange(1).await?;
    let page = shop
        .erase(shop.person, conversation(CONVERSATION), DELETED)
        .await?;
    assert!(page.more_remaining);
    assert!(page.versions.contains(&memory(&asked)));
    assert!(!page.versions.contains(&memory(&answered)));
    let between = shop.why(&decision).await?;
    assert_eq!(texts(&between), Vec::<&str>::new());
    assert_eq!(between["sentences"]["deleted"], 2);
    let page = shop
        .erase(shop.person, conversation(CONVERSATION), DELETED)
        .await?;
    assert!(page.versions.contains(&memory(&answered)));
    assert!(!page.more_remaining);
    assert_eq!(shop.why(&decision).await?, between);

    let (asked, answered, decision) = exchange(20).await?;
    shop.erase(shop.person, ids(&[&answered]), DELETED).await?;
    assert_eq!(texts(&shop.why(&decision).await?), [QUESTION]);
    shop.erase(shop.person, ids(&[&asked]), DELETED).await?;
    assert_eq!(shop.why(&decision).await?["sentences"]["deleted"], 2);
    shop.env.shutdown().await;
    Ok(())
}

/// `Proxiima.Decisions.the_read_names_what_would_refuse`: before anything is
/// erased the read names each decision a group was given words of, with the
/// person's own statement and how many sentences it has. What a colleague
/// decided since is not told. A page that should have found nothing left
/// refuses, names the same decision and writes nothing.
#[tokio::test]
async fn erase_cause_the_read_names_the_shared_decisions_beforehand() -> TestResult {
    let shop = Shop::new("proxiima_erase_cause_read").await?;
    let (made, turn) = shop.slots().await?;
    let decision = handle_of(&made)?;
    shop.noted(CONVERSATION, "Private", "Nobody else knows.")
        .await?;
    let whole = || conversation(CONVERSATION);
    assert_eq!(shop.given_words(whole()).await?, []);
    shop.give_to_group(&decision).await?;
    assert_eq!(shop.given_words(whole()).await?, [], "nothing was given");
    shop.give_words(&[slot(&made, 0), slot(&made, 1)]).await?;
    let admin = shop.env.admin().await?;
    let series: Uuid = sqlx::query_scalar("SELECT handle FROM proxiima_core.memory WHERE t = $1")
        .bind(Uuid::parse_str(&decision)?)
        .fetch_one(&admin)
        .await?;
    admin.close().await;

    let shared = |sentences| SharedDecision {
        series: SeriesHandle::new(series),
        handle: memory(&decision),
        statement: SLOTS.into(),
        held_by: shop.group,
        sentences,
    };
    assert_eq!(shop.given_words(whole()).await?, [shared(2)]);
    assert_eq!(shop.given_words(ids(&[&turn])).await?, [shared(1)]);
    assert_eq!(shop.given_words(said_before_now()).await?, [shared(1)]);
    assert_eq!(shop.given_words(conversation("codex/other")).await?, []);

    let before = shop.decision_rows().await?;
    shop.refuses_what_the_host_did_not_ask().await?;
    let refused = shop.erase(shop.person, whole(), TAKEN_BACK).await;
    assert_given_words_remain(refused, &[&decision]);
    assert_eq!(shop.decision_rows().await?, before);
    assert!(!shop.tables_with(&turn).await?.is_empty());

    // Left with the group, they are the group's, and the read is empty.
    let theirs = shop.colleague_why(&decision).await?;
    assert_eq!(texts(&theirs), [QUEUE, FIFTEEN]);
    shop.erase(shop.person, whole(), DELETED).await?;
    assert_eq!(shop.colleague_why(&decision).await?, theirs);
    assert_eq!(shop.given_words(whole()).await?, []);
    assert_eq!(
        shop.count(
            "SELECT count(*) FROM proxiima_core.decision_sentence_original
              WHERE words IS NULL AND given"
        )
        .await?,
        2,
        "the originals are gone and still say what the group has"
    );
    assert!(!shop.export(shop.person).await?.contains("forty people"));
    shop.env.shutdown().await;
    Ok(())
}

/// The read goes page by page and names every decision once.
#[tokio::test]
async fn erase_cause_the_read_is_paged() -> TestResult {
    let shop = Shop::new("proxiima_erase_cause_pages").await?;
    let expected = shop.given_beyond_a_page().await?;
    let engine = shop.env.engine();
    let first = engine
        .given_words_of(
            shop.env.system_authority(),
            shop.person,
            &conversation(CONVERSATION),
            None,
        )
        .await?;
    assert_eq!(first.decisions.len(), GIVEN_WORDS_PAGE);
    assert!(first.next.is_some());
    let mut named: Vec<_> = shop
        .given_words(conversation(CONVERSATION))
        .await?
        .into_iter()
        .map(|decision| decision.handle)
        .collect();
    named.sort_unstable_by_key(|handle| handle.into_inner());
    assert_eq!(named, expected);
    shop.env.shutdown().await;
    Ok(())
}

/// A share that commits while the page waits for its sentences is seen by the
/// page, which refuses. What it was asked to delete is all still there
/// (`Proxiima.Decisions.deletionOrder`).
#[tokio::test]
async fn erase_cause_a_share_in_between_refuses_the_page() -> TestResult {
    let shop = Shop::new("proxiima_erase_cause_race").await?;
    let (made, turn) = shop.slots().await?;
    let decision = handle_of(&made)?;
    shop.give_to_group(&decision).await?;
    assert_eq!(shop.given_words(conversation(CONVERSATION)).await?, []);

    let slots = [slot(&made, 0)];
    let (given, page) = Box::pin(shop.one_after_the_other(
        &decision,
        shop.give_words(&slots),
        shop.erase(shop.person, conversation(CONVERSATION), TAKEN_BACK),
    ))
    .await?;
    given?;

    assert_given_words_remain(page, &[&decision]);
    assert_eq!(texts(&shop.why(&decision).await?), [QUEUE, FIFTEEN]);
    assert!(!shop.tables_with(&turn).await?.is_empty());

    // The host starts again at the take back, and the page passes.
    let taken = shop.take_back_words(conversation(CONVERSATION)).await?;
    assert_eq!((taken.sentences, taken.more_remaining), (1, false));
    shop.erase(shop.person, conversation(CONVERSATION), TAKEN_BACK)
        .await?;
    assert_eq!(shop.tables_with(FIFTEEN).await?, Vec::<String>::new());
    assert_eq!(shop.held_by(&slot(&made, 0)).await?, "nobody");
    shop.env.shutdown().await;
    Ok(())
}

/// `Proxiima.Decisions.a_deletion_takes_the_words_back`: a person who left the
/// group takes back what they gave it and deletes the conversation. The words
/// leave the group's reads, its search, its export and every version, a
/// forgotten one included; its decision stays. A sentence of another
/// conversation stays with the group.
#[tokio::test]
async fn erase_cause_a_deletion_takes_the_words_back() -> TestResult {
    let shop = Shop::new("proxiima_erase_cause_take_back").await?;
    let (made, _) = shop.slots().await?;
    let first = handle_of(&made)?;
    let elsewhere = "Nobody waits longer than a song.";
    let corrected = shop
        .call(
            DECIDE,
            json!({"statement": "Pickup slots are 20 minutes", "supersedes": first,
                   "rests_on": [{"said": elsewhere, "speaker": "person",
                                 "conversation_id": "codex/other"},
                                {"said": "Then make it 20.", "speaker": "person",
                                 "conversation_id": CONVERSATION}]}),
        )
        .await?;
    let second = handle_of(&corrected)?;
    shop.call("core_forget", json!({"memory": first})).await?;
    shop.give_to_group(&second).await?;
    let slots: Vec<String> = (0..4).map(|at| slot(&corrected, at)).collect();
    shop.give_words(&slots).await?;
    shop.env.revoke(&shop.me).await?;
    let them = (shop.colleague, &shop.theirs);
    assert_eq!(
        shop.found(them, "forty people").await?,
        std::slice::from_ref(&second)
    );
    assert_eq!(texts(&shop.colleague_why(&second).await?).len(), 4);
    assert!(shop.export(shop.group).await?.contains("forty people"));

    // The read and the refusal name the newest version with such a sentence.
    let named = shop.given_words(conversation(CONVERSATION)).await?;
    assert_eq!(named.len(), 1);
    assert_eq!(named[0].handle, memory(&second));
    assert_eq!(named[0].statement, "Pickup slots are 20 minutes");
    assert_eq!(named[0].sentences, 3);
    let refused = shop
        .erase(shop.person, conversation(CONVERSATION), TAKEN_BACK)
        .await;
    assert_given_words_remain(refused, &[&second]);

    let taken = shop.take_back_words(conversation(CONVERSATION)).await?;

    assert_eq!((taken.sentences, taken.more_remaining), (3, false));
    let theirs = shop.colleague_why(&second).await?;
    assert_eq!(texts(&theirs), [elsewhere]);
    assert_eq!(
        theirs["decision"]["statement"],
        "Pickup slots are 20 minutes"
    );
    assert_eq!(
        shop.found(them, "forty people").await?,
        Vec::<String>::new()
    );
    assert_eq!(
        shop.found(them, "longer than a song").await?,
        std::slice::from_ref(&second)
    );
    let export = shop.export(shop.group).await?;
    assert!(export.contains(elsewhere));
    for gone in ["forty people", FIFTEEN] {
        assert!(!export.contains(gone), "{gone}");
    }
    assert_eq!(
        shop.tables_with(FIFTEEN).await?,
        ["proxiima_core.decision_sentence_original"],
        "the person's own copy waits for the erase"
    );

    shop.erase(shop.person, conversation(CONVERSATION), TAKEN_BACK)
        .await?;
    for gone in ["forty people", FIFTEEN] {
        assert_eq!(shop.tables_with(gone).await?, Vec::<String>::new());
    }
    assert_eq!(shop.colleague_why(&second).await?, theirs);
    shop.env.shutdown().await;
    Ok(())
}

/// `Proxiima.Decisions.a_page_leaves_a_place_only_beside_given_words`: a
/// sentence deleted before, between or after others moves none of them, for the
/// group and for the person. That holds for sentences one call noted and for a
/// question and an answer of one time. The person's row keeps the place
/// of a sentence the group still has, a second deletion changes nothing, and a
/// sentence nobody else has leaves nothing but its count.
#[tokio::test]
async fn erase_cause_a_deletion_moves_no_sentence_that_is_left() -> TestResult {
    let shop = Shop::new("proxiima_erase_cause_order").await?;
    let all = [
        QUESTION,
        "Yes.",
        "The first note.",
        "The second note.",
        "The third note.",
    ];
    for (case, goes) in [
        // The answer's turn alone, then the whole conversation.
        ("answer", vec![1]),
        ("whole", vec![0, 1, 3]),
    ] {
        let said_in = format!("codex/{case}");
        let mut turns = Vec::new();
        for (speaker, text) in [("agent", QUESTION), ("user", "Yes.")] {
            let turn = shop
                .call(
                    "core_record_utterance",
                    json!({"conversation_id": said_in, "speaker": speaker, "text": text,
                           "observed_at": "2026-03-02T09:00:00Z",
                           "idempotency_key": format!("{case}-{speaker}")}),
                )
                .await?;
            turns.push(handle_of(&turn)?);
        }
        let noted = |words: &str, id: &str| {
            let speaker = "person";
            json!({"said": words, "speaker": speaker, "conversation_id": id})
        };
        let rests_on = json!([
            {"turn": turns[0], "anchor": "until 17:00"},
            {"turn": turns[1], "anchor": "Yes", "answers": 0},
            noted(all[2], "codex/kept"),
            noted(all[3], &said_in),
            noted(all[4], "codex/kept"),
        ]);
        let mut left = all.to_vec();
        left.retain(|text| !goes.iter().any(|at| all[*at] == *text));
        // Never given, given but back in the space of the person since, where
        // no other space has the words, and held by the group.
        let mut decisions = Vec::new();
        for held in ["alone", "back", "group"] {
            let made = shop
                .call(
                    DECIDE,
                    json!({"statement": format!("{case} {held}"), "rests_on": rests_on}),
                )
                .await?;
            let decision = handle_of(&made)?;
            let slots: Vec<String> = (0..all.len()).map(|at| slot(&made, at)).collect();
            if held != "alone" {
                shop.give_to_group(&decision).await?;
                shop.give_words(&slots).await?;
            }
            if held == "back" {
                shop.env
                    .engine()
                    .move_group_to_personal(&shop.me, shop.group.as_group())
                    .await?;
            }
            assert_eq!(texts(&shop.why(&decision).await?), all, "{case} {held}");
            let mut places = shop.places_of(&slots).await?;
            assert!(places.iter().all(Option::is_some));
            if held != "group" {
                for at in &goes {
                    places[*at] = None;
                }
            }
            decisions.push((held, decision, slots, places));
        }
        // The second round finds nothing to do.
        for round in [1, 2] {
            let gone = if case == "whole" {
                conversation(&said_in)
            } else {
                ids(&[&turns[1]])
            };
            shop.erase(shop.person, gone, DELETED).await?;
            for (held, decision, slots, places) in &decisions {
                let seen = format!("{case} {held} {round}");
                let why = shop.why(decision).await?;
                if *held == "group" {
                    assert_eq!(texts(&why), all, "{seen}");
                    assert_eq!(texts(&shop.colleague_why(decision).await?), all, "{seen}");
                } else {
                    assert_eq!(texts(&why), left, "{seen}");
                    assert_eq!(why["sentences"]["deleted"], goes.len(), "{seen}");
                }
                assert_eq!(&shop.places_of(slots).await?, places, "{seen}");
            }
        }
    }
    shop.env.shutdown().await;
    Ok(())
}

/// The place a deleted sentence keeps tells the time and the turn. It stands in
/// the person's own row and export while the group has the words, and nowhere
/// in the group's.
#[tokio::test]
async fn erase_cause_the_place_that_stays_is_the_persons_alone() -> TestResult {
    let shop = Shop::new("proxiima_erase_cause_place").await?;
    let (made, turn) = shop.slots().await?;
    let decision = handle_of(&made)?;
    let sentence = slot(&made, 0);
    shop.give_to_group(&decision).await?;
    shop.give_words(&[sentence.clone(), slot(&made, 1)]).await?;
    shop.erase(shop.person, conversation(CONVERSATION), DELETED)
        .await?;

    let place = shop.place_of(&sentence).await?.ok_or("a place")?;
    let turn = turn.replace('-', "");
    assert!(place.contains(&turn), "{place}");
    let (own, theirs) = (
        shop.export(shop.person).await?,
        shop.export(shop.group).await?,
    );
    assert!(own.contains(&place), "{own}");
    assert!(
        theirs.contains(FIFTEEN) && !theirs.contains(&turn),
        "{theirs}"
    );
    assert!(!shop.rows(shop.group).await?.contains(&turn));
    shop.env.shutdown().await;
    Ok(())
}

/// The person deleted the turn of an answer and left the words with the group.
/// The question still takes that answer along when they take it back
/// (`Proxiima.Decisions.a_question_taken_back_takes_its_answers`).
#[tokio::test]
async fn erase_cause_a_question_takes_a_deleted_answer_back() -> TestResult {
    let shop = Shop::new("proxiima_erase_cause_deleted_answer").await?;
    let mut turns = Vec::new();
    for (speaker, text) in [("agent", QUESTION), ("user", "Yes.")] {
        let turn = shop
            .call(
                "core_record_utterance",
                json!({"conversation_id": CONVERSATION, "speaker": speaker, "text": text,
                       "idempotency_key": speaker}),
            )
            .await?;
        turns.push(handle_of(&turn)?);
    }
    let made = shop
        .call(
            DECIDE,
            json!({"statement": SLOTS, "rests_on": [
                {"turn": turns[0], "anchor": "until 17:00"},
                {"turn": turns[1], "anchor": "Yes", "answers": 0}]}),
        )
        .await?;
    let decision = handle_of(&made)?;
    shop.give_to_group(&decision).await?;
    shop.give_words(&[slot(&made, 0), slot(&made, 1)]).await?;
    shop.erase(shop.person, ids(&[&turns[1]]), DELETED).await?;
    assert_eq!(
        texts(&shop.colleague_why(&decision).await?),
        [QUESTION, "Yes."]
    );

    let named = shop.given_words(conversation(CONVERSATION)).await?;
    assert_eq!(named[0].sentences, 2);
    let taken = shop.take_back_words(conversation(CONVERSATION)).await?;
    assert_eq!((taken.sentences, taken.more_remaining), (2, false));
    assert_eq!(texts(&shop.colleague_why(&decision).await?), [""; 0]);
    assert_eq!(shop.place_of(&slot(&made, 1)).await?, None);
    shop.erase(shop.person, conversation(CONVERSATION), TAKEN_BACK)
        .await?;
    shop.env.shutdown().await;
    Ok(())
}

/// A correction of the group's decision came into the group after the words were
/// given. The person takes them back and deletes the conversation, and neither
/// a search nor the export of the group has them.
#[tokio::test]
async fn erase_cause_a_correction_in_the_group_loses_the_words_too() -> TestResult {
    let shop = Shop::new("proxiima_erase_cause_correction").await?;
    let (made, _) = shop.slots().await?;
    let first = handle_of(&made)?;
    shop.give_to_group(&first).await?;
    shop.give_words(&[slot(&made, 0), slot(&made, 1)]).await?;
    let corrected = shop
        .call(
            DECIDE,
            json!({"statement": "Pickup slots are 20 minutes", "supersedes": first}),
        )
        .await?;
    let second = handle_of(&corrected)?;
    assert_ne!(second, first);
    shop.give_to_group(&second).await?;
    let them = (shop.colleague, &shop.theirs);
    assert!(shop.found(them, "forty people").await?.contains(&second));

    let taken = shop.take_back_words(conversation(CONVERSATION)).await?;
    assert_eq!((taken.sentences, taken.more_remaining), (2, false));
    shop.erase(shop.person, conversation(CONVERSATION), TAKEN_BACK)
        .await?;

    assert_eq!(
        shop.found(them, "forty people").await?,
        Vec::<String>::new()
    );
    let export = shop.export(shop.group).await?;
    for gone in ["forty people", FIFTEEN] {
        assert!(!export.contains(gone), "{gone}");
        assert_eq!(shop.tables_with(gone).await?, Vec::<String>::new());
    }
    shop.env.shutdown().await;
    Ok(())
}

/// A colleague corrects the group's decision after its person took a sentence
/// back or deleted it, and before that. The correction lists the sentence all
/// the same (`Causa.Decisions.no_sentence_is_lost_in_silence`). Every reader
/// finds as many sentences in it as in the decision it corrects, each counted
/// the same way, and no word comes back.
#[tokio::test]
async fn erase_cause_a_colleagues_correction_counts_the_emptied_sentence() -> TestResult {
    const LEFT: &str = "The oven is slow.";
    let shop = Shop::new("proxiima_erase_cause_colleague_corrects").await?;
    let viewer = someone();
    let viewers = shop
        .env
        .stored_in(viewer, shop.group, Role::viewer())
        .await?;
    // Whether the words are taken back, the cause of the erase, and what the
    // person and the others read, are told they deleted and may not read. Words
    // left with the group are read there by its members, the person included.
    let cases = [
        (true, None, (2, 0, 0), (1, 0, 1)),
        (true, Some(TAKEN_BACK), (1, 1, 0), (1, 0, 1)),
        (false, Some(DELETED), (2, 0, 0), (2, 0, 0)),
    ];
    for (at, (taken, cause, own, others)) in cases.into_iter().enumerate() {
        for corrected_first in [false, true] {
            let case = format!("{at} {corrected_first}");
            let gone = format!("Sparrows nest in tray {at}{corrected_first}.");
            let talk = format!("codex/{case}");
            let made = shop
                .call(
                    DECIDE,
                    json!({"statement": format!("Slots {case}"), "rests_on": [
                        {"said": gone, "speaker": "person", "conversation_id": talk},
                        {"said": LEFT, "speaker": "person", "conversation_id": "codex/left"}]}),
                )
                .await?;
            let decision = handle_of(&made)?;
            shop.give_to_group(&decision).await?;
            shop.give_words(&[slot(&made, 0), slot(&made, 1)]).await?;
            let correct = async || -> TestResult<String> {
                let corrected = json!({"statement": format!("Corrected {case}"),
                                       "supersedes": decision});
                handle_of(&shop.colleague_calls(DECIDE, corrected).await?)
            };
            let act = async || -> TestResult {
                if taken {
                    let taken = shop.take_back_words(conversation(&talk)).await?;
                    assert_eq!(taken.sentences, 1);
                }
                if let Some(cause) = cause {
                    shop.erase(shop.person, conversation(&talk), cause).await?;
                }
                Ok(())
            };
            let correction = if corrected_first {
                let correction = correct().await?;
                act().await?;
                correction
            } else {
                act().await?;
                correct().await?
            };
            let counted = |why: &Value, (read, deleted, not_readable): (usize, u64, u64)| {
                let sentences = &why["sentences"];
                assert_eq!(texts(why).len(), read, "{case}: {why}");
                assert_eq!(
                    sentences["deleted"].as_u64().unwrap_or(0),
                    deleted,
                    "{case}: {why}"
                );
                assert_eq!(sentences["not_readable"], not_readable, "{case}: {why}");
                sentences.clone()
            };
            let theirs = counted(&shop.colleague_why(&decision).await?, others);
            assert_eq!(
                counted(&shop.colleague_why(&correction).await?, others),
                theirs,
                "{case}: the private correction"
            );

            let share = json!({"action": "transfer_to_owner", "entity": correction,
                               "to_owner": shop.group.into_inner()});
            shop.colleague_calls("core_transfer", share).await?;
            for version in [&decision, &correction] {
                let uri = format!("proxiima://memory/{version}/why");
                let seen = shop.env.read_as_member(viewer, &viewers, &uri).await?;
                assert_eq!(counted(&seen, others), theirs, "{case}: a viewer");
                assert_eq!(
                    counted(&shop.colleague_why(version).await?, others),
                    theirs,
                    "{case}: the colleague"
                );
            }
            let mine = counted(&shop.why(&decision).await?, own);
            assert_eq!(
                counted(&shop.why(&correction).await?, own),
                mine,
                "{case}: the person"
            );
            let held = shop.tables_with(&gone).await?;
            match (taken, cause) {
                (true, None) => {
                    assert_eq!(held, ["proxiima_core.decision_sentence_original"], "{case}");
                }
                (true, Some(_)) => assert!(held.is_empty(), "{case}: {held:?}"),
                (false, _) => {}
            }
        }
    }
    shop.env.shutdown().await;
    Ok(())
}

/// The person deletes a conversation, leaves its words with the group and later
/// moves the group's decision into their own space
/// (`Proxiima.Decisions.a_deleted_sentence_never_comes_back`). The words do not
/// come along, one of another conversation does, and the same calls made again
/// change nothing.
#[tokio::test]
async fn erase_cause_a_deleted_sentence_does_not_come_back() -> TestResult {
    let shop = Shop::new("proxiima_erase_cause_comes_back").await?;
    let kept = "Nobody waits longer than a song.";
    let made = shop
        .call(
            DECIDE,
            json!({"statement": SLOTS, "rests_on": [
                {"said": FIFTEEN, "speaker": "person", "conversation_id": CONVERSATION},
                {"said": kept, "speaker": "person", "conversation_id": "codex/other"}]}),
        )
        .await?;
    let decision = handle_of(&made)?;
    let slots = [slot(&made, 0), slot(&made, 1)];
    shop.give_to_group(&decision).await?;
    shop.give_words(&slots).await?;
    shop.erase(shop.person, conversation(CONVERSATION), DELETED)
        .await?;
    assert_eq!(shop.tables_with(FIFTEEN).await?.len(), 2);

    shop.env
        .engine()
        .move_group_to_personal(&shop.me, shop.group.as_group())
        .await?;

    let settled = shop.decision_rows().await?;
    let own = shop.why(&decision).await?;
    assert_eq!(texts(&own), [kept]);
    assert_eq!(own["sentences"]["deleted"], 1);
    assert_eq!(shop.tables_with(FIFTEEN).await?, Vec::<String>::new());
    assert_eq!(shop.place_of(&slots[0]).await?, None);
    for cause in [DELETED, TAKEN_BACK] {
        let taken = shop.take_back_words(conversation(CONVERSATION)).await?;
        assert_eq!((taken.sentences, taken.more_remaining), (0, false));
        shop.erase(shop.person, conversation(CONVERSATION), cause)
            .await?;
        assert_eq!(shop.decision_rows().await?, settled);
    }
    shop.env.shutdown().await;
    Ok(())
}

/// `Proxiima.Decisions.no_stop_leaves_the_words_with_the_group`: the host
/// stops after the first commit of a take back that needs two calls. An erase
/// refuses then and deletes nothing, the read names what is left, and the same
/// calls made again end the deletion. Made once more they change nothing.
#[tokio::test]
async fn erase_cause_a_deletion_stopped_halfway_is_taken_up_again() -> TestResult {
    let shop = Shop::new("proxiima_erase_cause_stop").await?;
    let whole = || conversation(CONVERSATION);
    let turn = shop.turn("user", 1, QUEUE).await?;
    let decisions = shop.given_beyond_a_page().await?;
    let filled = async |copies| shop.count(copies).await;
    let own = "SELECT count(words) FROM proxiima_core.decision_sentence_original";
    let theirs = "SELECT count(words) FROM proxiima_core.decision_sentence";
    let all = i64::try_from(decisions.len())?;

    let taken = shop.take_back_words(whole()).await?;
    assert_eq!(
        (taken.sentences, taken.more_remaining),
        (GIVEN_WORDS_PAGE, true)
    );
    assert_eq!((filled(own).await?, filled(theirs).await?), (all, 1));

    let left = shop.given_words(whole()).await?;
    assert_eq!(left.len(), 1);
    let named = left[0].handle.into_inner().to_string();
    let refused = shop.erase(shop.person, whole(), TAKEN_BACK).await;
    assert_given_words_remain(refused, &[&named]);
    assert_eq!((filled(own).await?, filled(theirs).await?), (all, 1));
    assert!(!shop.tables_with(&turn).await?.is_empty());

    let taken = shop.take_back_words(whole()).await?;
    assert_eq!((taken.sentences, taken.more_remaining), (1, false));
    shop.erase(shop.person, whole(), TAKEN_BACK).await?;
    assert_eq!((filled(own).await?, filled(theirs).await?), (0, 0));

    let after = shop.decision_rows().await?;
    let taken = shop.take_back_words(whole()).await?;
    assert_eq!((taken.sentences, taken.more_remaining), (0, false));
    shop.erase(shop.person, whole(), TAKEN_BACK).await?;
    assert_eq!(shop.decision_rows().await?, after);
    shop.env.shutdown().await;
    Ok(())
}

/// Replays `Proxiima.Decisions.heldAfterCall`: each call from each place an
/// earlier attempt can have stopped at
/// (`Proxiima.Decisions.the_calls_follow_the_read_and_the_page`,
/// `Proxiima.Decisions.a_call_with_nothing_to_do_changes_nothing`).
#[tokio::test]
async fn erase_cause_calls_match_ledger_vectors() -> TestResult {
    let shop = Shop::new("proxiima_erase_cause_calls").await?;
    let vectors: Value =
        serde_json::from_str(include_str!("../../../../core/tests/ledger_vectors.json"))?;
    let cases = vectors["Proxiima.Decisions.heldAfterCall"]
        .as_array()
        .ok_or("no vectors of heldAfterCall")?;
    assert_eq!(cases.len(), 8);
    for (at, case) in cases.iter().enumerate() {
        let held = case["in"][1].as_str().ok_or("a holder")?;
        let said_in = format!("codex/call-{at}");
        let made = shop.noted(&said_in, SLOTS, FIFTEEN).await?;
        let sentence = slot(&made, 0);
        shop.give_to_group(&handle_of(&made)?).await?;
        if matches!(held, "both" | "group") {
            shop.give_words(std::slice::from_ref(&sentence)).await?;
        }
        if matches!(held, "group" | "nobody") {
            shop.erase(shop.person, conversation(&said_in), DELETED)
                .await?;
        }
        assert_eq!(shop.held_by(&sentence).await?, held, "{case}");
        match case["in"][0].as_str() {
            Some("takeBackGivenWords") => {
                let taken = shop.take_back_words(conversation(&said_in)).await?;
                assert_eq!(taken.sentences, usize::from(held == "both"), "{case}");
            }
            Some("eraseTurns") => {
                let erased = shop
                    .erase(shop.person, conversation(&said_in), TAKEN_BACK)
                    .await;
                assert_eq!(erased.is_err(), held == "both", "{case}");
            }
            other => panic!("unknown call {other:?}"),
        }
        assert_eq!(case["out"], shop.held_by(&sentence).await?, "{case}");
    }
    shop.env.shutdown().await;
    Ok(())
}

/// `Causa.Decisions.a_decision_checks_its_turns_under_the_fence`: a decision
/// that read a turn before the deletion committed and writes after it is
/// refused as a whole, and names only the sentence whose turn is gone. The
/// deleted words come back in no row, neither as proven ones nor as noted ones.
#[tokio::test]
async fn erase_cause_a_decision_in_flight_brings_no_word_back() -> TestResult {
    let shop = Shop::new("proxiima_erase_cause_in_flight").await?;
    let piece = "One half of a longer message.";
    let kept = shop
        .call(
            "core_record_utterance",
            json!({"conversation_id": "codex/kept", "speaker": "user", "text": "We open at ten.",
                   "observed_at": "2026-03-02T08:00:00Z", "idempotency_key": "kept"}),
        )
        .await?;
    let kept = json!({"turn": handle_of(&kept)?, "anchor": "ten"});
    for (minute, words, by_turn) in [
        (10, QUEUE, true),
        (20, FIFTEEN, false),
        (30, piece, true),
        (40, piece, false),
    ] {
        let turn = shop.turn("user", minute, words).await?;
        if words == piece {
            // A second turn of the same time makes the first one noted.
            shop.call(
                "core_record_utterance",
                json!({"conversation_id": CONVERSATION, "speaker": "user", "text": "And the rest.",
                       "observed_at": format!("2026-03-02T09:{minute:02}:00Z"),
                       "idempotency_key": format!("the-rest-{minute}")}),
            )
            .await?;
        }
        let mut page = shop
            .env
            .engine()
            .system_unit_of_work(shop.env.system_authority())?;
        let erased = page
            .erase_conversation_turns(
                shop.person,
                conversation(CONVERSATION),
                DELETED,
                EraseMode::Erase,
            )
            .await?;
        assert!(!erased.more_remaining);
        let admin = shop.env.admin().await?;
        let commit_once_the_decision_waits = async {
            let waits = async {
                while !sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks l JOIN pg_stat_activity a USING (pid)
                      WHERE a.datname = current_database() AND NOT l.granted)",
                )
                .fetch_one(&admin)
                .await
                .expect("the lock view")
                {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            };
            tokio::time::timeout(std::time::Duration::from_secs(4), waits)
                .await
                .expect("the decision waits for the page");
            page.commit().await.expect("the page commits");
        };
        let quoted = if by_turn {
            json!({"turn": turn, "anchor": words})
        } else {
            json!({"said": words, "speaker": "person", "conversation_id": CONVERSATION})
        };
        let (made, ()) = tokio::join!(
            shop.call(
                DECIDE,
                json!({"statement": SLOTS, "rests_on": [kept, quoted]})
            ),
            commit_once_the_decision_waits
        );
        admin.close().await;

        let refused = made?;
        assert_eq!(refused["recorded"], false, "{refused}");
        assert_eq!(codes(&refused), ["turn_not_usable"]);
        assert_eq!(refused["refusals"][0]["item"], 1);
        assert_eq!(shop.tables_with(words).await?, Vec::<String>::new());
        assert_eq!(shop.tables_with(CONVERSATION).await?, Vec::<String>::new());
        assert_eq!(
            shop.count("SELECT count(*) FROM proxiima_core.decision_v1")
                .await?,
            0
        );
    }
    shop.env.shutdown().await;
    Ok(())
}

/// Words a person gave stop nothing the group does: an erase of the group's
/// own turns passes, and so does the erase of the group.
#[tokio::test]
async fn erase_cause_a_groups_own_erase_is_never_blocked() -> TestResult {
    let shop = Shop::new("proxiima_erase_cause_group").await?;
    let (made, _) = shop.slots().await?;
    let decision = handle_of(&made)?;
    shop.give_to_group(&decision).await?;
    shop.give_words(&[slot(&made, 0), slot(&made, 1)]).await?;
    let before = shop.decision_rows().await?;
    shop.erase(shop.group, conversation(CONVERSATION), TAKEN_BACK)
        .await?;
    assert_eq!(shop.decision_rows().await?, before);

    shop.env.revoke(&shop.me).await?;
    shop.env.revoke(&shop.theirs).await?;
    let erased = shop
        .env
        .engine()
        .erase_group_owner(&shop.env.system(), shop.group.as_group())
        .await?;
    assert!(
        matches!(erased, proxiima::OwnerEraseOutcome::Completed { .. }),
        "{erased:?}"
    );
    assert_eq!(shop.count(ORIGINALS).await?, 0);
    shop.env.shutdown().await;
    Ok(())
}

/// Copies the tables an erase of sentences writes and answers the statements
/// that bring back every column it may write, as a restored backup does.
async fn backup(admin: &sqlx::PgPool) -> TestResult<Vec<proxiima_core::SqlText>> {
    let mut restore = Vec::new();
    for (table, on) in [
        ("decision_sentence_original", "slot"),
        ("decision_sentence", "slot"),
        ("decision_v1", "t"),
    ] {
        let mut copy = proxiima_core::SqlText::new("CREATE TABLE public.");
        copy.push(table)
            .push(" AS SELECT * FROM proxiima_core.")
            .push(table);
        sqlx::query(copy).execute(admin).await?;
        let columns: Vec<String> = sqlx::query_scalar(
            "SELECT attname::text FROM pg_catalog.pg_attribute
              WHERE attrelid = to_regclass('proxiima_core.' || $1) AND attnum > 0
                AND NOT attisdropped AND attgenerated = ''
                AND attname NOT IN ('t', 'slot', 'statement')",
        )
        .bind(table)
        .fetch_all(admin)
        .await?;
        let mut sql = proxiima_core::SqlText::new("UPDATE proxiima_core.");
        sql.push(table).push(" r SET ");
        for (at, column) in columns.iter().enumerate() {
            let column = proxiima_core::PgIdent::column(column)?;
            sql.push(if at == 0 { "" } else { ", " })
                .push_ident(&column)
                .push(" = b.")
                .push_ident(&column);
        }
        sql.push(" FROM public.")
            .push(table)
            .push(" b WHERE b.")
            .push(on)
            .push(" = r.")
            .push(on);
        restore.push(sql);
    }
    Ok(restore)
}

/// `Proxiima.Decisions.a_repeated_erase_changes_no_sentence`: a repeat finds
/// nothing. After a restore brought the words back, the same calls clear them
/// again, the group's copy included where the person took it back, and leave
/// the rows as the first ones did.
#[tokio::test]
async fn erase_cause_the_erase_is_repeated_after_a_restore() -> TestResult {
    let whole = || conversation(CONVERSATION);
    for (database, cause) in [
        ("proxiima_erase_cause_restore", DELETED),
        ("proxiima_erase_cause_restore_given", TAKEN_BACK),
    ] {
        let shop = Shop::new(database).await?;
        let (made, _) = shop.slots().await?;
        let decision = handle_of(&made)?;
        if cause == TAKEN_BACK {
            shop.give_to_group(&decision).await?;
            shop.give_words(&[slot(&made, 0), slot(&made, 1)]).await?;
        }
        let delete = async || -> TestResult<Vec<String>> {
            if cause == TAKEN_BACK {
                shop.take_back_words(whole()).await?;
            }
            shop.erase(shop.person, whole(), cause).await?;
            shop.decision_rows().await
        };
        let admin = shop.env.admin().await?;
        let restore = backup(&admin).await?;
        let after = delete().await?;
        assert_eq!(delete().await?, after);

        for sql in restore {
            sqlx::query(sql).execute(&admin).await?;
        }
        admin.close().await;
        assert_eq!(texts(&shop.why(&decision).await?), [QUEUE, FIFTEEN]);
        if cause == TAKEN_BACK {
            let refused = shop.erase(shop.person, whole(), cause).await;
            assert_given_words_remain(refused, &[&decision]);
        }
        assert_eq!(delete().await?, after);
        shop.env.shutdown().await;
    }
    Ok(())
}

/// Replays `Proxiima.Decisions.erasePage`, `Proxiima.Decisions.namedBeforehand`
/// and `Proxiima.Decisions.rowAfterErase` over the calls the host makes. Each
/// case has a decision of its own, with one sentence of a conversation of its
/// own.
#[tokio::test]
async fn erase_cause_matches_ledger_vectors() -> TestResult {
    let shop = Shop::new("proxiima_erase_cause_vectors").await?;
    let vectors: Value =
        serde_json::from_str(include_str!("../../../../core/tests/ledger_vectors.json"))?;
    let rule = |name: &str| {
        vectors[format!("Proxiima.Decisions.{name}")]
            .as_array()
            .cloned()
            .ok_or_else(|| format!("no vectors of {name}"))
    };
    let answer = |rows: &[Value], input: Value| {
        rows.iter()
            .find(|row| row["in"] == input)
            .map_or_else(|| panic!("no vector for {input}"), |row| row["out"].clone())
    };
    let (beforehand, row_after) = (rule("namedBeforehand")?, rule("rowAfterErase")?);
    let keeps_place = rule("keepsPlace")?;
    let cases = rule("erasePage")?;
    assert_eq!(cases.len(), 24);
    for (at, case) in cases.iter().enumerate() {
        let input = &case["in"];
        let cause = match &input[0] {
            cause if cause == "aged" => EraseCause::Aged,
            cause => EraseCause::PersonDeleted {
                given: match cause["personDeleted"][0].as_str() {
                    Some("leave") => GivenWords::Leave,
                    Some("takeBack") => GivenWords::TakeBack,
                    other => panic!("unknown choice {other:?}"),
                },
            },
        };
        let (deleted, goes) = (input[1] == "deleted", input[2] == true);
        let given = input[3] == true;
        let said_in = format!("codex/case-{at}");
        let made = shop.noted(&said_in, SLOTS, FIFTEEN).await?;
        let decision = handle_of(&made)?;
        let sentence = slot(&made, 0);
        if given {
            shop.give_to_group(&decision).await?;
            shop.give_words(std::slice::from_ref(&sentence)).await?;
        }
        if deleted {
            shop.erase(shop.person, conversation(&said_in), DELETED)
                .await?;
        }
        let selection = conversation(if goes { &said_in } else { "codex/none" });
        let state = async || -> TestResult<(bool, bool)> {
            let admin = shop.env.admin().await?;
            let state = sqlx::query_as(
                "SELECT s.words IS NOT NULL, o.words IS NOT NULL
                   FROM proxiima_core.decision_sentence s
                   JOIN proxiima_core.decision_sentence_original o USING (t, slot)
                  WHERE slot = $1",
            )
            .bind(Uuid::parse_str(&sentence)?)
            .fetch_one(&admin)
            .await?;
            admin.close().await;
            Ok(state)
        };
        let (row_before, original_before) = state().await?;
        let place_before = shop.place_of(&sentence).await?;
        assert_eq!(original_before, !deleted, "{case}");
        assert_eq!(place_before.is_some(), given || !deleted, "{case}");

        let named = !shop.given_words(selection.clone()).await?.is_empty();
        let expected = answer(&beforehand, json!([input[1], input[2], input[3]]));
        assert_eq!(expected, named, "{case}");

        let erased = shop.erase(shop.person, selection, cause).await;
        let refused = erased.is_err();
        if refused {
            assert_given_words_remain(erased, &[&decision]);
        }
        let (row, original) = state().await?;
        let filled = |filled| if filled { "filled" } else { "blank" };
        let out = case["out"].as_str().ok_or("an answer")?;
        assert_eq!(refused, out == "refuseGivenWordsRemain", "{case}");
        let cleared = matches!(out, "clear" | "clearOriginalAlone");
        assert_eq!(original, original_before && !cleared, "{case}");
        let left = if original { "held" } else { "deleted" };
        let keeps = answer(&keeps_place, json!([left, given])) == true;
        let place = shop.place_of(&sentence).await?;
        assert_eq!(place, place_before.filter(|_| keeps), "{case}");
        assert_eq!(
            answer(&row_after, json!([out, filled(row_before)])),
            filled(row),
            "{case}"
        );
    }
    shop.env.shutdown().await;
    Ok(())
}
