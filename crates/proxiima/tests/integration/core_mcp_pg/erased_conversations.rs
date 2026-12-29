//! What the store remembers when a person deletes a conversation
//! (`Proxiima.Erased`).

use std::sync::Arc;

use proxiima::spiice::{
    EraseMode, SeriesEraseError, SeriesEraseReceipt, SeriesEraseRefusalKind, SeriesSelection,
    SpiiceBundle,
};
use proxiima::testkit::SplitRoleDb;
use proxiima::{BuiltProxiima, CoreMcpTools, Proxiima, SpiiceServices};
use proxiima_core::{
    AuthzContext, ConversationErasure, EraseCause, GIVEN_WORDS_PAGE, GivenWords, GivenWordsTaken,
    GroupId, MemoryId, OwnerEraseOutcome, OwnerId, OwnerRoles, Role, SharedDecision,
    SpiiceRegistry, SystemAuthority, UserId,
};
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use super::{
    AgentMemoryApp, ResolvedAuthz, call_test_model_tool, clone_split_core_db, db_url,
    read_test_model_resource, space_authz, storage, stored,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const SINGLE: &str = "core_record_utterance";
const BATCH: &str = "core_record_utterance_batch";
const DECIDE: &str = "core_decide";
const CONVERSATION: &str = "codex/harbour";

const LEAVE: EraseCause = EraseCause::PersonDeleted {
    given: GivenWords::Leave,
};
const TAKE_BACK: EraseCause = EraseCause::PersonDeleted {
    given: GivenWords::TakeBack,
};

struct EveryDropProven;

#[async_trait::async_trait]
impl proxiima::OwnerDropProofPort for EveryDropProven {
    async fn verify_personal_owner_dropped(
        &self,
        _user_id: UserId,
        _drop_event_id: &str,
    ) -> Result<bool, proxiima::AccessError> {
        Ok(true)
    }
}

struct ErasedHome {
    split_db: SplitRoleDb,
    built: BuiltProxiima,
    tools: CoreMcpTools,
    person: OwnerId,
    me: ResolvedAuthz,
    group: OwnerId,
    other: OwnerId,
    other_authz: ResolvedAuthz,
}

impl ErasedHome {
    async fn new(prefix: &str) -> TestResult<Self> {
        let split_db = clone_split_core_db(prefix).await?;
        let person = OwnerId::from(UserId::new(Uuid::now_v7()));
        let other = OwnerId::from(UserId::new(Uuid::now_v7()));
        let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(split_db.runtime_url().to_owned())
                    .store_number(0)
                    .platform_database_url(split_db.platform_url().to_owned())
                    .owner(person)
                    .owner_drop_proof(Arc::new(EveryDropProven))
                    .served_surface(proxiima_core::ServedSurface::All)
                    .clock_offset_for_tests(time::Duration::ZERO)
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let me = stored(
            split_db.name(),
            space_authz(person, vec![person, group], Role::admin()),
        )
        .await?;
        let other_authz = stored(
            split_db.name(),
            space_authz(other, vec![other], Role::admin()),
        )
        .await?;
        Ok(Self {
            split_db,
            built,
            tools,
            person,
            me,
            group,
            other,
            other_authz,
        })
    }

    fn engine(&self) -> &proxiima_core::Engine {
        self.built.host().engine()
    }

    fn system_authority(&self) -> &SystemAuthority {
        self.built.system_authority()
    }

    fn system(&self) -> AuthzContext {
        AuthzContext::for_system(
            self.system_authority(),
            OwnerRoles::empty_for_subject(UserId::new(Uuid::now_v7())),
        )
    }

    async fn admin(&self) -> TestResult<sqlx::PgPool> {
        Ok(sqlx::PgPool::connect(&db_url(self.split_db.name())).await?)
    }

    /// Build a second engine + tool surface over the same PostgreSQL database
    /// whose memory UUID generator clock is shifted by `offset`, simulating a
    /// second process with clock skew.
    async fn clock_shifted(
        &self,
        offset: time::Duration,
    ) -> TestResult<(Arc<proxiima_core::Engine>, SystemAuthority, CoreMcpTools)> {
        let mut registry = SpiiceRegistry::new();
        AgentMemoryApp::register(&mut registry)?;
        let registry = registry.freeze_or_panic_for_tests();
        let pg = Arc::new(
            storage(&self.split_db)
                .await?
                .with_spiices(&registry)
                .with_clock_offset_for_tests(offset),
        );
        let (engine, authority) =
            proxiima_core::Engine::new_with_system_authority_or_panic_for_tests(
                registry,
                pg.storage_ports(),
            );
        let engine = Arc::new(engine);
        let tools = CoreMcpTools::new(Arc::clone(&engine), SpiiceServices::default());
        Ok((engine, authority, tools))
    }

    async fn call(&self, tool: &str, args: Value) -> TestResult<Value> {
        Ok(call_test_model_tool(&self.tools, self.me.clone(), self.person, tool, args).await?)
    }

    async fn call_as_other(&self, tool: &str, args: Value) -> TestResult<Value> {
        Ok(call_test_model_tool(
            &self.tools,
            self.other_authz.clone(),
            self.other,
            tool,
            args,
        )
        .await?)
    }

    async fn why(&self, decision: &str) -> TestResult<Value> {
        Ok(read_test_model_resource(
            &self.tools,
            self.me.clone(),
            self.person,
            &format!("proxiima://memory/{decision}/why"),
        )
        .await?)
    }

    async fn begin_erase(
        &self,
        owner: OwnerId,
        conversation_id: &str,
    ) -> TestResult<ConversationErasure> {
        Ok(self
            .engine()
            .begin_conversation_erase(self.system_authority(), owner, conversation_id)
            .await?)
    }

    async fn erase_page(
        &self,
        owner: OwnerId,
        selection: SeriesSelection,
        cause: EraseCause,
    ) -> Result<SeriesEraseReceipt, SeriesEraseError> {
        let mut unit = self.engine().system_unit_of_work(self.system_authority())?;
        let receipt = unit
            .erase_conversation_turns(owner, selection, cause, EraseMode::Erase)
            .await?;
        unit.commit().await?;
        Ok(receipt)
    }

    async fn erase_all_pages(
        &self,
        owner: OwnerId,
        selection: &SeriesSelection,
        cause: EraseCause,
    ) -> TestResult<u64> {
        let mut versions = 0u64;
        loop {
            let receipt = self.erase_page(owner, selection.clone(), cause).await?;
            versions += receipt.versions_erased;
            if !receipt.more_remaining {
                return Ok(versions);
            }
        }
    }

    async fn given_words(
        &self,
        owner: OwnerId,
        selection: &SeriesSelection,
    ) -> TestResult<Vec<SharedDecision>> {
        let mut out = Vec::new();
        let mut after = None;
        loop {
            let page = self
                .engine()
                .given_words_of(self.system_authority(), owner, selection, after)
                .await?;
            assert!(page.decisions.len() <= GIVEN_WORDS_PAGE);
            out.extend(page.decisions);
            after = page.next;
            if after.is_none() {
                return Ok(out);
            }
        }
    }

    async fn take_back_all(
        &self,
        owner: OwnerId,
        selection: &SeriesSelection,
    ) -> TestResult<GivenWordsTaken> {
        let mut total_sentences = 0usize;
        loop {
            let taken = self
                .engine()
                .take_back_given_words(self.system_authority(), owner, selection)
                .await?;
            total_sentences += taken.sentences;
            if !taken.more_remaining {
                return Ok(GivenWordsTaken {
                    sentences: total_sentences,
                    more_remaining: false,
                });
            }
        }
    }

    async fn transfer_to_group(&self, decision: &str) -> TestResult {
        self.call(
            "core_transfer",
            json!({
                "action": "transfer_to_owner",
                "entity": decision,
                "to_owner": self.group.into_inner(),
            }),
        )
        .await?;
        Ok(())
    }

    async fn give_slots(&self, slots: &[String]) -> TestResult {
        let admin = self.admin().await?;
        let mut tx = admin.begin().await?;
        let uuids: Vec<Uuid> = slots
            .iter()
            .map(|slot| Uuid::parse_str(slot.as_str()))
            .collect::<Result<_, _>>()?;
        for statement in [
            "UPDATE proxiima_core.decision_sentence_original SET given = true
              WHERE slot = ANY($1::uuid[])",
            "UPDATE proxiima_core.decision_sentence s
                SET words = o.words, speaker = o.speaker, proof = o.proof, said_at = o.said_at,
                    tool = o.tool, answers = o.answers, recorded_apart = o.recorded_apart,
                    \"position\" = (SELECT count(*) FROM proxiima_core.decision_sentence_original e
                                    WHERE e.place <= o.place)
               FROM proxiima_core.decision_sentence_original o
              WHERE o.slot = s.slot AND s.slot = ANY($1::uuid[])",
            "UPDATE proxiima_core.decision_v1 d
                SET given_text = (SELECT string_agg(s.words, E'\\n')
                                    FROM proxiima_core.decision_sentence s
                                   WHERE s.slot = ANY(listing.sentences))
               FROM proxiima_core.decision_statement listing
              WHERE listing.t = d.t AND listing.sentences && $1::uuid[]",
            "UPDATE proxiima_core.projection p
                SET search_tsv = proxiima_core.lexical_tsv(p.lexical_language,
                        proxiima_core.lexical_join(VARIADIC ARRAY[d.statement, d.given_text]))
               FROM proxiima_core.decision_v1 d
               JOIN proxiima_core.decision_statement listing USING (t)
              WHERE p.memory_id = d.t AND listing.sentences && $1::uuid[]",
        ] {
            sqlx::query(statement)
                .bind(&uuids)
                .execute(tx.as_mut())
                .await?;
        }
        tx.commit().await?;
        admin.close().await;
        Ok(())
    }

    async fn memory_exists(&self, handle: &str) -> TestResult<bool> {
        let admin = self.admin().await?;
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM proxiima_core.memory_including_forgotten WHERE t = $1)",
        )
        .bind(Uuid::parse_str(handle)?)
        .fetch_one(&admin)
        .await?;
        admin.close().await;
        Ok(exists)
    }

    /// Assert that an emptied sentence's original row clears `words`, `turn`,
    /// `conversation_id`, `noted_by` and `noted_via`.
    async fn assert_sentence_emptied(&self, slot: &str) -> TestResult {
        let admin = self.admin().await?;
        let row: (bool, bool, bool, bool, bool) = sqlx::query_as(
            "SELECT words IS NULL, turn IS NULL, conversation_id IS NULL,
                    noted_by IS NULL, noted_via IS NULL
               FROM proxiima_core.decision_sentence_original
              WHERE slot = $1",
        )
        .bind(Uuid::parse_str(slot)?)
        .fetch_one(&admin)
        .await?;
        admin.close().await;
        assert_eq!(
            row,
            (true, true, true, true, true),
            "emptied sentence {slot} must clear words, turn, conversation_id, noted_by and noted_via"
        );
        Ok(())
    }

    /// Assert every original sentence listed by `decision` is emptied,
    /// including `noted_by` and `noted_via`.
    async fn assert_decision_sentences_emptied(&self, decision: &str) -> TestResult {
        let admin = self.admin().await?;
        let slots: Vec<Uuid> = sqlx::query_scalar(
            "SELECT unnest(sentences) FROM proxiima_core.decision_statement WHERE t = $1",
        )
        .bind(Uuid::parse_str(decision)?)
        .fetch_all(&admin)
        .await?;
        admin.close().await;
        assert!(!slots.is_empty(), "decision {decision} has no sentences");
        for slot in slots {
            self.assert_sentence_emptied(&slot.to_string()).await?;
        }
        Ok(())
    }

    async fn record_shared_proven(
        &self,
        turn_id: &str,
        anchor: &str,
        statement: &str,
    ) -> TestResult<String> {
        let made = self
            .call(
                DECIDE,
                json!({
                    "statement": statement,
                    "rests_on": [{"turn": turn_id, "anchor": anchor}],
                }),
            )
            .await?;
        let id = handle_str(&made)?;
        let slot = slot_of(&made, 0)?;
        self.transfer_to_group(&id).await?;
        self.give_slots(&[slot]).await?;
        Ok(id)
    }

    async fn record_noted(&self, statement: &str, words: &str) -> TestResult<(String, String)> {
        let made = self
            .call(
                DECIDE,
                json!({
                    "statement": statement,
                    "rests_on": [{
                        "said": words,
                        "speaker": "person",
                        "conversation_id": CONVERSATION,
                    }],
                }),
            )
            .await?;
        Ok((handle_str(&made)?, slot_of(&made, 0)?))
    }

    async fn record_shared_noted(&self, statement: &str, words: &str) -> TestResult<String> {
        let (id, slot) = self.record_noted(statement, words).await?;
        self.transfer_to_group(&id).await?;
        self.give_slots(&[slot]).await?;
        Ok(id)
    }

    async fn shutdown(self) {
        self.built.shutdown().await;
    }
}

fn turn_args(key: &str, conversation: &str, text: &str, observed_at: Option<&str>) -> Value {
    let mut args = json!({
        "idempotency_key": key,
        "conversation_id": conversation,
        "speaker": "user",
        "text": text,
    });
    if let Some(at) = observed_at {
        args["observed_at"] = json!(at);
    }
    args
}

fn handle_str(reply: &Value) -> TestResult<String> {
    Ok(reply["handle"].as_str().ok_or("missing handle")?.to_owned())
}

fn memory_id(reply: &Value) -> TestResult<MemoryId> {
    Ok(MemoryId::new(Uuid::parse_str(&handle_str(reply)?)?))
}

fn slot_of(decision: &Value, index: usize) -> TestResult<String> {
    Ok(decision["sentences"][index]["sentence"]
        .as_str()
        .ok_or("missing sentence slot")?
        .to_owned())
}

fn why_texts(why: &Value) -> Vec<&str> {
    why["sentences"]["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item["text"].as_str())
        .collect()
}

fn assert_erased_reply(reply: &Value) {
    assert_eq!(reply, &json!({"erased": true}));
    assert!(reply.get("handle").is_none());
}

fn format_ts(ts: time::OffsetDateTime) -> TestResult<String> {
    Ok(ts.format(&Rfc3339)?)
}

fn until_selection(conversation_id: &str, erasure: ConversationErasure) -> SeriesSelection {
    SeriesSelection::ConversationTurnsUntil {
        conversation_id: conversation_id.into(),
        erasure,
    }
}

/// Stops the first transaction that runs a statement of kind `$event` on
/// `$table`, right behind it, for as long as the test holds advisory lock
/// `4711`. Another transaction proceeds without blocking on `4712`.
macro_rules! stop_at {
    ($pool:expr, $table:literal, $event:literal) => {{
        for statement in [
            "CREATE OR REPLACE FUNCTION public.stop_erased_here() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN
                 IF pg_try_advisory_xact_lock(4712) THEN
                     PERFORM pg_advisory_xact_lock_shared(4711);
                 END IF;
                 RETURN NULL;
             END $$",
            concat!(
                "DROP TRIGGER IF EXISTS stop_erased_here ON proxiima_core.",
                $table
            ),
            concat!(
                "CREATE TRIGGER stop_erased_here AFTER ",
                $event,
                " ON proxiima_core.",
                $table,
                " FOR EACH STATEMENT EXECUTE FUNCTION public.stop_erased_here()"
            ),
        ] {
            sqlx::query(statement).execute($pool).await?;
        }
    }};
}

pub(super) async fn waiting_locks(pool: &sqlx::PgPool) -> TestResult<i64> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM pg_stat_activity
          WHERE datname = current_database() AND wait_event_type = 'Lock'",
    )
    .fetch_one(pool)
    .await?)
}

async fn run_beside(
    pool: &sqlx::PgPool,
    first: impl Future<Output = TestResult>,
    second: impl Future<Output = TestResult>,
) -> TestResult {
    let mut gate = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(4711)")
        .execute(gate.as_mut())
        .await?;
    let done = std::sync::atomic::AtomicBool::new(false);
    let reached = async |count| -> TestResult {
        for _ in 0..500 {
            if done.load(std::sync::atomic::Ordering::SeqCst) || waiting_locks(pool).await? >= count
            {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        Err(format!("{count} transactions never waited on locks").into())
    };
    let started = tokio::sync::Notify::new();
    let (first_res, second_res, gate_res) = tokio::join!(
        Box::pin(first),
        Box::pin(async {
            started.notified().await;
            let ended = second.await;
            done.store(true, std::sync::atomic::Ordering::SeqCst);
            ended
        }),
        async {
            reached(1).await?;
            started.notify_one();
            reached(2).await?;
            gate.commit().await?;
            TestResult::Ok(())
        }
    );
    first_res?;
    second_res?;
    gate_res
}

/// After a `PersonDeleted` erase, an erased request key is answered
/// `{"erased": true}` without a handle in a later transaction, under another
/// conversation id, and with changed text. No words or title are kept, and no
/// dangling `ingest_keys` rows remain.
#[tokio::test]
async fn erased_key_is_refused_across_conversations_and_changed_text_with_no_words_kept()
-> TestResult {
    let home = ErasedHome::new("proxiima_erased_key_refused").await?;
    let secret_words = "unique-harbour-secret-phrase-7491";
    let stored_reply = home
        .call(
            SINGLE,
            turn_args("msg-k1", CONVERSATION, secret_words, None),
        )
        .await?;
    let stored_id = handle_str(&stored_reply)?;

    let erasure = home.begin_erase(home.person, CONVERSATION).await?;
    let erased = home
        .erase_all_pages(home.person, &until_selection(CONVERSATION, erasure), LEAVE)
        .await?;
    assert_eq!(erased, 1);
    assert!(!home.memory_exists(&stored_id).await?);

    // Same key, same conversation, same text -> erased.
    assert_erased_reply(
        &home
            .call(
                SINGLE,
                turn_args("msg-k1", CONVERSATION, secret_words, None),
            )
            .await?,
    );
    // Same key, ANOTHER conversation id -> erased.
    assert_erased_reply(
        &home
            .call(
                SINGLE,
                turn_args("msg-k1", "codex/another-conversation", secret_words, None),
            )
            .await?,
    );
    // Same key, CHANGED text and another conversation -> erased.
    assert_erased_reply(
        &home
            .call(
                SINGLE,
                turn_args(
                    "msg-k1",
                    "codex/third-conversation",
                    "completely changed words",
                    None,
                ),
            )
            .await?,
    );

    // No dangling ingest_keys rows, and no words or title in the two tables.
    let admin = home.admin().await?;
    let dangling_keys: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM proxiima_core.ingest_keys WHERE owner_id = $1 AND t = $2",
    )
    .bind(home.person.into_inner())
    .bind(Uuid::parse_str(&stored_id)?)
    .fetch_one(&admin)
    .await?;
    assert_eq!(dangling_keys, 0);

    let key_table_text: Vec<String> = sqlx::query_scalar(
        "SELECT to_jsonb(k)::text FROM proxiima_core.erased_utterance_key k WHERE owner_id = $1",
    )
    .bind(home.person.into_inner())
    .fetch_all(&admin)
    .await?;
    assert!(!key_table_text.is_empty());
    for row in &key_table_text {
        assert!(!row.contains(secret_words));
        assert!(!row.contains("msg-k1"));
        assert!(!row.contains("title"));
    }
    let conv_table_text: Vec<String> = sqlx::query_scalar(
        "SELECT to_jsonb(c)::text FROM proxiima_core.erased_conversation c WHERE owner_id = $1",
    )
    .bind(home.person.into_inner())
    .fetch_all(&admin)
    .await?;
    assert_eq!(conv_table_text.len(), 1);
    assert!(!conv_table_text[0].contains(secret_words));
    assert!(!conv_table_text[0].contains("title"));
    admin.close().await;

    home.shutdown().await;
    Ok(())
}

/// Erasing a message stored without an `idempotency_key` leaves no row in
/// `erased_utterance_key` (no digest of message words is kept); sending it
/// again with its original time still answers `{"erased": true}` through the
/// conversation's `said_until` row.
#[tokio::test]
async fn keyless_erased_turn_keeps_no_key_row_and_is_refused_by_time() -> TestResult {
    let home = ErasedHome::new("proxiima_erased_keyless").await?;
    let old_ts = format_ts(time::OffsetDateTime::now_utc() - time::Duration::minutes(5))?;
    let keyless_args = json!({
        "conversation_id": CONVERSATION,
        "speaker": "user",
        "text": "short secret",
        "observed_at": old_ts,
    });
    let stored_reply = home.call(SINGLE, keyless_args.clone()).await?;
    let stored_id = handle_str(&stored_reply)?;

    let erasure = home.begin_erase(home.person, CONVERSATION).await?;
    let erased = home
        .erase_all_pages(home.person, &until_selection(CONVERSATION, erasure), LEAVE)
        .await?;
    assert_eq!(erased, 1);
    assert!(!home.memory_exists(&stored_id).await?);

    let admin = home.admin().await?;
    let key_rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM proxiima_core.erased_utterance_key WHERE owner_id = $1",
    )
    .bind(home.person.into_inner())
    .fetch_one(&admin)
    .await?;
    assert_eq!(key_rows, 0, "keyless turns must keep no digest row");
    admin.close().await;

    // Sent again with its old time (< said_until) -> erased via conversation row.
    assert_erased_reply(&home.call(SINGLE, keyless_args).await?);

    home.shutdown().await;
    Ok(())
}

/// A new key in an erased conversation is answered `{"erased": true}` when
/// said before the yes (`said_until`), and stored with `t > until` when said
/// after it or without a time.
#[tokio::test]
async fn new_key_in_erased_conversation_judged_by_time_against_the_yes() -> TestResult {
    let home = ErasedHome::new("proxiima_erased_conv_new_keys").await?;
    let erasure = home.begin_erase(home.person, CONVERSATION).await?;
    let yes_at = erasure.said_until;

    let before_yes = format_ts(yes_at - time::Duration::seconds(30))?;
    let after_yes = format_ts(yes_at + time::Duration::seconds(30))?;

    // Said before the yes -> erased.
    let pre = home
        .call(
            SINGLE,
            turn_args("new-pre", CONVERSATION, "said earlier", Some(&before_yes)),
        )
        .await?;
    assert_erased_reply(&pre);

    // Said after the yes -> stored with id > until, replayable.
    let post = home
        .call(
            SINGLE,
            turn_args("new-post", CONVERSATION, "said later", Some(&after_yes)),
        )
        .await?;
    let post_id = memory_id(&post)?;
    assert!(post_id.into_inner() > erasure.until.into_inner());
    assert_eq!(post["idempotent_replay"], false);
    let post_replay = home
        .call(
            SINGLE,
            turn_args("new-post", CONVERSATION, "said later", Some(&after_yes)),
        )
        .await?;
    assert_eq!(
        post_replay,
        json!({"handle": post_id.into_inner().to_string(), "idempotent_replay": true})
    );

    // Without a time -> stored with id > until, replayable.
    let untimed = home
        .call(
            SINGLE,
            turn_args("new-untimed", CONVERSATION, "no timestamp", None),
        )
        .await?;
    let untimed_id = memory_id(&untimed)?;
    assert!(untimed_id.into_inner() > erasure.until.into_inner());
    assert_eq!(untimed["idempotent_replay"], false);

    // Erasing below `until` leaves both post-yes turns intact.
    let erased = home
        .erase_all_pages(home.person, &until_selection(CONVERSATION, erasure), LEAVE)
        .await?;
    assert_eq!(erased, 0);
    assert!(
        home.memory_exists(&post_id.into_inner().to_string())
            .await?
    );
    assert!(
        home.memory_exists(&untimed_id.into_inner().to_string())
            .await?
    );

    home.shutdown().await;
    Ok(())
}

/// A batch of three with one erased message (at middle, first, or last
/// position) stores two and gives three answers in exact request order.
#[tokio::test]
async fn batch_of_three_with_one_erased_stores_two_in_request_order() -> TestResult {
    let home = ErasedHome::new("proxiima_erased_batch_three").await?;
    home.call(
        SINGLE,
        turn_args("gone-key", CONVERSATION, "erased turn", None),
    )
    .await?;
    let erasure = home.begin_erase(home.person, CONVERSATION).await?;
    assert_eq!(
        home.erase_all_pages(home.person, &until_selection(CONVERSATION, erasure), LEAVE)
            .await?,
        1
    );
    let before_yes = format_ts(erasure.said_until - time::Duration::seconds(30))?;
    let after_yes = format_ts(erasure.said_until + time::Duration::seconds(30))?;

    // Erased key in the middle (index 1).
    let mid = home
        .call(
            BATCH,
            json!({
                "turns": [
                    turn_args("b-ok-1", "codex/other", "first stays", None),
                    turn_args("gone-key", "codex/other", "erased middle", None),
                    turn_args("b-ok-2", CONVERSATION, "third stays", Some(&after_yes)),
                ]
            }),
        )
        .await?;
    let mid_results = mid["results"].as_array().ok_or("mid results")?;
    assert_eq!(mid_results.len(), 3);
    assert_eq!(mid_results[0]["idempotent_replay"], false);
    assert_erased_reply(&mid_results[1]);
    assert_eq!(mid_results[2]["idempotent_replay"], false);
    assert!(home.memory_exists(&handle_str(&mid_results[0])?).await?);
    assert!(home.memory_exists(&handle_str(&mid_results[2])?).await?);

    // Pre-yes new key at index 0.
    let first = home
        .call(
            BATCH,
            json!({
                "turns": [
                    turn_args("pre-first", CONVERSATION, "too early", Some(&before_yes)),
                    turn_args("b-ok-3", "codex/other", "second stays", None),
                    turn_args("b-ok-4", CONVERSATION, "third untimed stays", None),
                ]
            }),
        )
        .await?;
    let first_results = first["results"].as_array().ok_or("first results")?;
    assert_eq!(first_results.len(), 3);
    assert_erased_reply(&first_results[0]);
    assert_eq!(first_results[1]["idempotent_replay"], false);
    assert_eq!(first_results[2]["idempotent_replay"], false);
    assert!(home.memory_exists(&handle_str(&first_results[1])?).await?);
    assert!(home.memory_exists(&handle_str(&first_results[2])?).await?);

    // Erased key at index 2.
    let last = home
        .call(
            BATCH,
            json!({
                "turns": [
                    turn_args("b-ok-5", "codex/other", "first stays", None),
                    turn_args("b-ok-6", CONVERSATION, "second stays", Some(&after_yes)),
                    turn_args("gone-key", CONVERSATION, "erased last", Some(&after_yes)),
                ]
            }),
        )
        .await?;
    let last_results = last["results"].as_array().ok_or("last results")?;
    assert_eq!(last_results.len(), 3);
    assert_eq!(last_results[0]["idempotent_replay"], false);
    assert_eq!(last_results[1]["idempotent_replay"], false);
    assert_erased_reply(&last_results[2]);
    assert!(home.memory_exists(&handle_str(&last_results[0])?).await?);
    assert!(home.memory_exists(&handle_str(&last_results[1])?).await?);

    home.shutdown().await;
    Ok(())
}

/// Until its erase takes it, a stored turn of an erased conversation answers
/// as stored before, also beside turns that are new or erased, and changed
/// words under its key still refuse the batch. Afterwards it is erased
/// (`Proxiima.Erased.Arrives.storedAlready`).
#[tokio::test]
async fn a_batch_answers_a_stored_turn_as_stored_until_its_erase_takes_it() -> TestResult {
    let home = ErasedHome::new("proxiima_erased_batch_stored").await?;
    let old = format_ts(time::OffsetDateTime::now_utc() - time::Duration::minutes(5))?;
    let stored = |text: &str| turn_args("stored-key", CONVERSATION, text, Some(&old));
    let kept = handle_str(&home.call(SINGLE, stored("said and stored")).await?)?;
    let erasure = home.begin_erase(home.person, CONVERSATION).await?;
    let batch = |new: &str, text: &str| {
        json!({"turns": [
            turn_args(new, "codex/other", new, None),
            stored(text),
            turn_args("late-key", CONVERSATION, "said and never sent", Some(&old)),
        ]})
    };

    let refused = home
        .call(BATCH, batch("new-1", "other words"))
        .await
        .expect_err("changed words under a stored key");
    assert!(refused.to_string().contains("turns[1]"), "{refused}");

    let before = home.call(BATCH, batch("new-1", "said and stored")).await?;
    let before = before["results"].as_array().ok_or("missing results")?;
    assert_eq!(
        before[0]["idempotent_replay"], false,
        "the refused batch stored nothing"
    );
    assert_eq!(
        before[1],
        json!({"handle": kept, "idempotent_replay": true})
    );
    assert_erased_reply(&before[2]);

    let selection = until_selection(CONVERSATION, erasure);
    assert_eq!(
        home.erase_all_pages(home.person, &selection, LEAVE).await?,
        1
    );
    let after = home.call(BATCH, batch("new-2", "other words")).await?;
    let after = after["results"].as_array().ok_or("missing results")?;
    assert_eq!(after[0]["idempotent_replay"], false);
    assert_erased_reply(&after[1]);
    assert_erased_reply(&after[2]);

    home.shutdown().await;
    Ok(())
}

async fn assert_waiting_writes_judged_by_row(
    home: &ErasedHome,
    admin: &sqlx::PgPool,
) -> TestResult {
    let conv_b = "codex/waiting-pre";
    stop_at!(admin, "erased_conversation", "INSERT");
    let pre_reply = std::sync::OnceLock::new();
    let pre_at = format_ts(time::OffsetDateTime::now_utc() - time::Duration::hours(1))?;
    Box::pin(run_beside(
        admin,
        async {
            let _ = home.begin_erase(home.person, conv_b).await?;
            Ok(())
        },
        async {
            let reply = home
                .call(
                    SINGLE,
                    turn_args("wait-pre", conv_b, "waited behind yes", Some(&pre_at)),
                )
                .await?;
            pre_reply.set(reply).expect("pre reply once");
            Ok(())
        },
    ))
    .await?;
    assert_erased_reply(pre_reply.get().expect("pre reply"));

    let conv_c = "codex/waiting-post";
    let until_c = std::sync::OnceLock::new();
    let post_reply = std::sync::OnceLock::new();
    Box::pin(run_beside(
        admin,
        async {
            let until = home.begin_erase(home.person, conv_c).await?;
            until_c.set(until).expect("until_c once");
            Ok(())
        },
        async {
            let reply = home
                .call(
                    SINGLE,
                    turn_args("wait-post", conv_c, "waited then stored", None),
                )
                .await?;
            post_reply.set(reply).expect("post reply once");
            Ok(())
        },
    ))
    .await?;
    let erasure_c = *until_c.get().expect("until_c");
    let post_id = memory_id(post_reply.get().expect("post reply"))?;
    assert!(post_id.into_inner() > erasure_c.until.into_inner());
    assert_eq!(
        home.erase_all_pages(home.person, &until_selection(conv_c, erasure_c), LEAVE)
            .await?,
        0
    );
    assert!(
        home.memory_exists(&post_id.into_inner().to_string())
            .await?
    );
    sqlx::query("DROP TRIGGER stop_erased_here ON proxiima_core.erased_conversation")
        .execute(admin)
        .await?;
    Ok(())
}

/// A write under way at the yes commits before `begin_conversation_erase` reads
/// the store's highest id and goes with the erase; a write that waited behind
/// the yes reads the committed `erased_conversation` row and is judged by it.
#[tokio::test]
async fn concurrent_write_under_way_goes_with_erase_and_waiting_write_is_judged_by_row()
-> TestResult {
    let home = ErasedHome::new("proxiima_erased_concurrency").await?;
    let admin = home.admin().await?;

    // Part A: write under way at the yes -> goes with the erase.
    stop_at!(&admin, "utterance_v1", "INSERT");
    let inflight_id = std::sync::OnceLock::new();
    let until_a = std::sync::OnceLock::new();
    Box::pin(run_beside(
        &admin,
        async {
            let reply = home
                .call(
                    SINGLE,
                    turn_args("inflight-1", CONVERSATION, "in flight at yes", None),
                )
                .await?;
            inflight_id
                .set(memory_id(&reply)?)
                .expect("inflight id once");
            Ok(())
        },
        async {
            let until = home.begin_erase(home.person, CONVERSATION).await?;
            until_a.set(until).expect("until_a once");
            Ok(())
        },
    ))
    .await?;
    let inflight_id = *inflight_id.get().expect("inflight id");
    let erasure_a = *until_a.get().expect("until_a");
    assert!(
        erasure_a.until.into_inner() > inflight_id.into_inner(),
        "begin_conversation_erase must mint strictly above the in-flight write"
    );
    assert_eq!(
        home.erase_all_pages(
            home.person,
            &until_selection(CONVERSATION, erasure_a),
            LEAVE
        )
        .await?,
        1
    );
    assert!(
        !home
            .memory_exists(&inflight_id.into_inner().to_string())
            .await?
    );

    sqlx::query("DROP TRIGGER stop_erased_here ON proxiima_core.utterance_v1")
        .execute(&admin)
        .await?;
    Box::pin(assert_waiting_writes_judged_by_row(&home, &admin)).await?;

    admin.close().await;
    home.shutdown().await;
    Ok(())
}

async fn assert_slow_yes_passes_fast_writer(
    home: &ErasedHome,
    slow_engine: &proxiima_core::Engine,
    slow_auth: &SystemAuthority,
    fast_tools: &CoreMcpTools,
) -> TestResult {
    let fast_conv = "codex/fast-writer";
    let ahead = call_test_model_tool(
        fast_tools,
        home.me.clone(),
        home.person,
        SINGLE,
        turn_args("ahead-1", fast_conv, "written by fast clock", None),
    )
    .await?;
    let ahead_id = memory_id(&ahead)?;
    let admin = home.admin().await?;
    let db_now: time::OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&admin)
        .await?;
    admin.close().await;

    let slow_erasure = slow_engine
        .begin_conversation_erase(slow_auth, home.person, fast_conv)
        .await?;
    assert!(slow_erasure.until.into_inner() > ahead_id.into_inner());
    assert!(
        slow_erasure.until.created_at() > slow_erasure.said_until + time::Duration::minutes(30),
        "until_t's embedded time is pulled ~1h ahead of said_until by the fast writer"
    );
    assert!(
        slow_erasure.said_until >= db_now - time::Duration::seconds(5),
        "said_until must come from the database clock, not the -1h process clock"
    );
    assert_eq!(
        home.erase_all_pages(
            home.person,
            &until_selection(fast_conv, slow_erasure),
            LEAVE
        )
        .await?,
        1
    );
    assert!(
        !home
            .memory_exists(&ahead_id.into_inner().to_string())
            .await?
    );

    // A new key said 1s after `said_until` is stored even though `until`'s
    // embedded time is an hour ahead (`Proxiima.Erased.afterYesJudgedBy`).
    let one_sec_after = format_ts(slow_erasure.said_until + time::Duration::seconds(1))?;
    let stored_after = home
        .call(
            SINGLE,
            turn_args(
                "after-db-clock",
                fast_conv,
                "said 1s after said_until",
                Some(&one_sec_after),
            ),
        )
        .await?;
    let stored_after_id = memory_id(&stored_after)?;
    assert!(stored_after_id.into_inner() > slow_erasure.until.into_inner());

    // A new key said 1s before `said_until` (or 30m before DB now) is erased.
    let one_sec_before = format_ts(slow_erasure.said_until - time::Duration::seconds(1))?;
    assert_erased_reply(
        &home
            .call(
                SINGLE,
                turn_args(
                    "before-db-clock",
                    fast_conv,
                    "said 1s before said_until",
                    Some(&one_sec_before),
                ),
            )
            .await?,
    );
    let thirty_min_before = format_ts(db_now - time::Duration::minutes(30))?;
    assert_erased_reply(
        &home
            .call(
                SINGLE,
                turn_args(
                    "before-db-now-30m",
                    fast_conv,
                    "said 30m before DB clock",
                    Some(&thirty_min_before),
                ),
            )
            .await?,
    );
    Ok(())
}

/// With a second process's clock set back an hour, a message (and a noted
/// decision sentence) stored after the yes gets an id above `until` and stays
/// after the last erase page and after repeating the erase. Conversely, calling
/// `begin_conversation_erase` on the slow clock still mints above a turn
/// stored on a fast clock while judging `said_at` by the database's `said_until`.
#[tokio::test]
async fn clock_set_back_an_hour_keeps_post_yes_messages_after_last_page_and_repeat() -> TestResult {
    let home = ErasedHome::new("proxiima_erased_clock_skew").await?;
    let (slow_engine, slow_auth, slow_tools) =
        home.clock_shifted(time::Duration::hours(-1)).await?;
    let (_, _, fast_tools) = home.clock_shifted(time::Duration::hours(1)).await?;

    let before = home
        .call(
            SINGLE,
            turn_args("before-yes", CONVERSATION, "before the yes", None),
        )
        .await?;
    let before_id = handle_str(&before)?;
    let erasure = home.begin_erase(home.person, CONVERSATION).await?;
    let after_ts = format_ts(erasure.said_until + time::Duration::seconds(30))?;

    let timed = call_test_model_tool(
        &slow_tools,
        home.me.clone(),
        home.person,
        SINGLE,
        turn_args(
            "after-timed",
            CONVERSATION,
            "after yes timed",
            Some(&after_ts),
        ),
    )
    .await?;
    let timed_id = memory_id(&timed)?;
    assert!(timed_id.into_inner() > erasure.until.into_inner());

    let untimed = call_test_model_tool(
        &slow_tools,
        home.me.clone(),
        home.person,
        SINGLE,
        turn_args("after-untimed", CONVERSATION, "after yes untimed", None),
    )
    .await?;
    let untimed_id = memory_id(&untimed)?;
    assert!(untimed_id.into_inner() > erasure.until.into_inner());

    let post_decision = call_test_model_tool(
        &slow_tools,
        home.me.clone(),
        home.person,
        DECIDE,
        json!({
            "statement": "Keep the slipway open",
            "rests_on": [{
                "said": "Open the slipway at dawn.",
                "speaker": "person",
                "conversation_id": CONVERSATION,
            }],
        }),
    )
    .await?;
    let post_decision_id = memory_id(&post_decision)?;
    assert!(post_decision_id.into_inner() > erasure.until.into_inner());

    let selection = until_selection(CONVERSATION, erasure);
    assert_eq!(
        home.erase_all_pages(home.person, &selection, LEAVE).await?,
        1
    );
    assert_eq!(
        home.erase_all_pages(home.person, &selection, LEAVE).await?,
        0
    );

    assert!(!home.memory_exists(&before_id).await?);
    assert!(
        home.memory_exists(&timed_id.into_inner().to_string())
            .await?
    );
    assert!(
        home.memory_exists(&untimed_id.into_inner().to_string())
            .await?
    );
    let why = home.why(&post_decision_id.into_inner().to_string()).await?;
    assert_eq!(why_texts(&why), ["Open the slipway at dawn."]);

    Box::pin(assert_slow_yes_passes_fast_writer(
        &home,
        &slow_engine,
        &slow_auth,
        &fast_tools,
    ))
    .await?;

    home.shutdown().await;
    Ok(())
}

/// After a restore to a point before the erase, repeating the take back and
/// erase with the same `(conversation, cause, choice, until)` leaves newer
/// messages alone, restores the `erased_conversation` row, and refuses the
/// erased ones again.
#[tokio::test]
async fn restore_to_before_erase_then_repeat_spares_newer_messages_and_refuses_erased_ones()
-> TestResult {
    let home = ErasedHome::new("proxiima_erased_restore_repeat").await?;
    let m1 = home
        .call(
            SINGLE,
            turn_args("r-1", CONVERSATION, "Old message one.", None),
        )
        .await?;
    let m1_id = handle_str(&m1)?;
    let m2 = home
        .call(
            SINGLE,
            turn_args("r-2", CONVERSATION, "Old message two.", None),
        )
        .await?;
    let m2_id = handle_str(&m2)?;
    let decision = home
        .call(
            DECIDE,
            json!({
                "statement": "Dock closes at six",
                "rests_on": [{"turn": m1_id, "anchor": "Old message one"}],
            }),
        )
        .await?;
    let decision_id = handle_str(&decision)?;
    let slot = slot_of(&decision, 0)?;
    home.transfer_to_group(&decision_id).await?;
    home.give_slots(&[slot]).await?;

    // Host calls `begin_conversation_erase` and journals `(CONVERSATION, TAKE_BACK, erasure)`.
    let erasure = home.begin_erase(home.person, CONVERSATION).await?;
    let selection = until_selection(CONVERSATION, erasure);

    // Simulate a database restore to right before `begin_conversation_erase`:
    // M1, M2 and the shared sentence are back, and `erased_conversation` +
    // `erased_utterance_key` have no rows. Then a newer message M3 arrives
    // after `until` (minted with a +1h clock so its id is above `until`).
    let admin = home.admin().await?;
    sqlx::query("DELETE FROM proxiima_core.erased_conversation WHERE owner_id = $1")
        .bind(home.person.into_inner())
        .execute(&admin)
        .await?;
    sqlx::query("DELETE FROM proxiima_core.erased_utterance_key WHERE owner_id = $1")
        .bind(home.person.into_inner())
        .execute(&admin)
        .await?;
    admin.close().await;

    let (_, _, fast_tools) = home.clock_shifted(time::Duration::hours(1)).await?;
    let after_ts = format_ts(erasure.said_until + time::Duration::seconds(30))?;
    let m3 = call_test_model_tool(
        &fast_tools,
        home.me.clone(),
        home.person,
        SINGLE,
        turn_args("r-3", CONVERSATION, "Newer message three.", Some(&after_ts)),
    )
    .await?;
    let m3_id = memory_id(&m3)?;
    assert!(m3_id.into_inner() > erasure.until.into_inner());

    // Host repeats take-back + erase with the SAME `(conversation, cause, choice, erasure)`.
    let taken = home.take_back_all(home.person, &selection).await?;
    assert_eq!(taken.sentences, 1);
    let erased = home
        .erase_all_pages(home.person, &selection, TAKE_BACK)
        .await?;
    assert_eq!(erased, 2);

    // M1 and M2 are gone; M3 is untouched.
    assert!(!home.memory_exists(&m1_id).await?);
    assert!(!home.memory_exists(&m2_id).await?);
    assert!(home.memory_exists(&m3_id.into_inner().to_string()).await?);

    // Re-sending M1's key or a pre-yes new key is refused again.
    assert_erased_reply(
        &home
            .call(
                SINGLE,
                turn_args("r-1", CONVERSATION, "Old message one.", None),
            )
            .await?,
    );
    let before_ts = format_ts(erasure.said_until - time::Duration::minutes(10))?;
    assert_erased_reply(
        &home
            .call(
                SINGLE,
                turn_args("r-pre", CONVERSATION, "Pre-yes resend.", Some(&before_ts)),
            )
            .await?,
    );

    home.shutdown().await;
    Ok(())
}

/// An aged turn keeps nothing in `erased_conversation` or
/// `erased_utterance_key` and is stored again if re-sent; erasing the whole
/// space removes both tables' rows for that owner while leaving other owners'
/// rows intact.
#[tokio::test]
async fn aged_turn_sent_again_is_stored_and_whole_space_erase_removes_keys_and_rows() -> TestResult
{
    let home = ErasedHome::new("proxiima_erased_aged_and_whole").await?;
    let old_ts = "2025-01-01T10:00:00Z";
    let aged = home
        .call(
            SINGLE,
            turn_args("aged-k1", "codex/aged", "old turn", Some(old_ts)),
        )
        .await?;
    let aged_id = handle_str(&aged)?;

    let cutoff = time::OffsetDateTime::now_utc();
    let aged_erased = home
        .erase_all_pages(
            home.person,
            &SeriesSelection::ConversationTurnsBefore {
                cutoff,
                kept_conversations: Vec::new(),
            },
            EraseCause::Aged,
        )
        .await?;
    assert_eq!(aged_erased, 1);
    assert!(!home.memory_exists(&aged_id).await?);

    let admin = home.admin().await?;
    let (conv_count, key_count): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM proxiima_core.erased_conversation WHERE owner_id = $1),
                (SELECT count(*) FROM proxiima_core.erased_utterance_key WHERE owner_id = $1)",
    )
    .bind(home.person.into_inner())
    .fetch_one(&admin)
    .await?;
    assert_eq!((conv_count, key_count), (0, 0));

    // Sending the aged turn again stores it (new handle, not erased).
    let restored = home
        .call(
            SINGLE,
            turn_args("aged-k1", "codex/aged", "old turn", Some(old_ts)),
        )
        .await?;
    let restored_id = handle_str(&restored)?;
    assert_ne!(restored_id, aged_id);
    assert_eq!(restored["idempotent_replay"], false);

    // PersonDeleted erase for both `person` and `other`, then whole-space erase
    // of `person` removes `person`'s rows from both tables and keeps `other`'s.
    home.call(SINGLE, turn_args("p-del", CONVERSATION, "mine", None))
        .await?;
    let p_until = home.begin_erase(home.person, CONVERSATION).await?;
    home.erase_all_pages(home.person, &until_selection(CONVERSATION, p_until), LEAVE)
        .await?;

    home.call_as_other(SINGLE, turn_args("o-del", CONVERSATION, "theirs", None))
        .await?;
    let o_until = home.begin_erase(home.other, CONVERSATION).await?;
    home.erase_all_pages(home.other, &until_selection(CONVERSATION, o_until), LEAVE)
        .await?;

    let outcome = home
        .engine()
        .erase_personal_owner(
            &home.system(),
            home.person.as_user(),
            "whole-space-drop-1".into(),
        )
        .await?;
    assert!(
        matches!(outcome, OwnerEraseOutcome::Completed { .. }),
        "{outcome:?}"
    );

    let (p_conv, p_key, o_conv, o_key): (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM proxiima_core.erased_conversation WHERE owner_id = $1),
                (SELECT count(*) FROM proxiima_core.erased_utterance_key WHERE owner_id = $1),
                (SELECT count(*) FROM proxiima_core.erased_conversation WHERE owner_id = $2),
                (SELECT count(*) FROM proxiima_core.erased_utterance_key WHERE owner_id = $2)",
    )
    .bind(home.person.into_inner())
    .bind(home.other.into_inner())
    .fetch_one(&admin)
    .await?;
    assert_eq!((p_conv, p_key), (0, 0));
    assert_eq!(o_conv, 1);
    assert!(o_key >= 1);
    admin.close().await;

    home.shutdown().await;
    Ok(())
}

/// Another person's conversation with the same id, and the same person's other
/// conversations, are untouched.
#[tokio::test]
async fn isolation_across_owners_and_conversations() -> TestResult {
    let home = ErasedHome::new("proxiima_erased_isolation").await?;

    let mine_erased = home
        .call(SINGLE, turn_args("same-k", CONVERSATION, "mine gone", None))
        .await?;
    let mine_other_conv = home
        .call(
            SINGLE,
            turn_args("other-conv-k", "codex/untouched", "mine stays", None),
        )
        .await?;
    let theirs_same_conv = home
        .call_as_other(
            SINGLE,
            turn_args("same-k", CONVERSATION, "theirs stays", None),
        )
        .await?;

    let erasure = home.begin_erase(home.person, CONVERSATION).await?;
    assert_eq!(
        home.erase_all_pages(home.person, &until_selection(CONVERSATION, erasure), LEAVE)
            .await?,
        1
    );

    assert!(!home.memory_exists(&handle_str(&mine_erased)?).await?);
    assert!(home.memory_exists(&handle_str(&mine_other_conv)?).await?);
    assert!(home.memory_exists(&handle_str(&theirs_same_conv)?).await?);

    let before_ts = format_ts(erasure.said_until - time::Duration::minutes(10))?;

    // Same person's other conversation still accepts pre-yes messages.
    let mine_other_pre = home
        .call(
            SINGLE,
            turn_args(
                "other-conv-pre",
                "codex/untouched",
                "still stored in other conv",
                Some(&before_ts),
            ),
        )
        .await?;
    assert_eq!(mine_other_pre["idempotent_replay"], false);

    // Other person's same-named conversation still replays `same-k` and accepts
    // pre-yes messages.
    let theirs_replay = home
        .call_as_other(
            SINGLE,
            turn_args("same-k", CONVERSATION, "theirs stays", None),
        )
        .await?;
    assert_eq!(theirs_replay["handle"], theirs_same_conv["handle"]);
    assert_eq!(theirs_replay["idempotent_replay"], true);

    let theirs_pre = home
        .call_as_other(
            SINGLE,
            turn_args(
                "theirs-pre",
                CONVERSATION,
                "other person pre-yes",
                Some(&before_ts),
            ),
        )
        .await?;
    assert_eq!(theirs_pre["idempotent_replay"], false);

    home.shutdown().await;
    Ok(())
}

/// `ConversationTurnsUntil` across `given_words_of`, `take_back_given_words`
/// and `erase_conversation_turns` for proven sentences (row 1), noted sentences
/// without a turn yet (row 2), and corrections listing an earlier noted
/// sentence again after the yes (row 4) (`Proxiima.Erased.earlierAgainstBound`).
#[tokio::test]
async fn bounded_selection_sentences_proven_noted_and_corrected() -> TestResult {
    let home = ErasedHome::new("proxiima_erased_sentences_bound").await?;

    // Before the yes: row 1 (proven), row 2 (noted), row 4 (initial noted).
    let turn_before_id = handle_str(
        &home
            .call(
                SINGLE,
                turn_args(
                    "s-turn-before",
                    CONVERSATION,
                    "Close the north lock at dusk.",
                    None,
                ),
            )
            .await?,
    )?;
    let d_proven_before_id = home
        .record_shared_proven(&turn_before_id, "north lock", "North lock closes at dusk")
        .await?;
    let d_noted_before_id = home
        .record_shared_noted("South lock opens at seven", "Open the south lock at seven.")
        .await?;
    let (d_first_id, slot_corrected) = home
        .record_noted("East pier uses rope", "Use hemp rope on the east pier.")
        .await?;

    let erasure = home.begin_erase(home.person, CONVERSATION).await?;
    let selection = until_selection(CONVERSATION, erasure);
    let after_ts = format_ts(erasure.said_until + time::Duration::seconds(30))?;

    // After the yes: row 1 (proven), row 2 (noted), row 4 (correction).
    let turn_after_id = handle_str(
        &home
            .call(
                SINGLE,
                turn_args(
                    "s-turn-after",
                    CONVERSATION,
                    "Keep the beacon lit all night.",
                    Some(&after_ts),
                ),
            )
            .await?,
    )?;
    let d_proven_after_id = home
        .record_shared_proven(&turn_after_id, "beacon lit", "Beacon stays lit")
        .await?;
    let d_noted_after_id = home
        .record_shared_noted("Foghorn checked weekly", "Test the foghorn each Monday.")
        .await?;
    let d_corrected_id = handle_str(
        &home
            .call(
                DECIDE,
                json!({
                    "statement": "East pier uses braided rope",
                    "supersedes": d_first_id,
                    "rests_on": [],
                    "drop": [],
                }),
            )
            .await?,
    )?;
    assert!(Uuid::parse_str(&d_corrected_id)? > erasure.until.into_inner());

    let admin = home.admin().await?;
    let noted_in: Uuid = sqlx::query_scalar(
        "SELECT noted_in FROM proxiima_core.decision_sentence_original WHERE slot = $1",
    )
    .bind(Uuid::parse_str(&slot_corrected)?)
    .fetch_one(&admin)
    .await?;
    assert_eq!(noted_in, Uuid::parse_str(&d_first_id)?);
    admin.close().await;

    Box::pin(assert_bounded_sentence_erase(
        &home,
        &selection,
        &turn_before_id,
        &turn_after_id,
        &[
            &d_proven_before_id,
            &d_noted_before_id,
            &d_first_id,
            &d_corrected_id,
        ],
        (&d_proven_after_id, &d_noted_after_id),
    ))
    .await?;

    home.shutdown().await;
    Ok(())
}

async fn assert_bounded_sentence_erase(
    home: &ErasedHome,
    selection: &SeriesSelection,
    turn_before_id: &str,
    turn_after_id: &str,
    erased_decisions: &[&str],
    kept_decisions: (&str, &str),
) -> TestResult {
    let shared_ids: Vec<String> = home
        .given_words(home.person, selection)
        .await?
        .iter()
        .map(|d| d.handle.into_inner().to_string())
        .collect();
    assert_eq!(shared_ids.len(), 2);
    assert!(shared_ids.iter().any(|id| id == erased_decisions[0]));
    assert!(shared_ids.iter().any(|id| id == erased_decisions[1]));

    let refused = home
        .erase_page(home.person, selection.clone(), TAKE_BACK)
        .await;
    assert!(matches!(
        refused,
        Err(SeriesEraseError::Refused(ref r)) if r.kind == SeriesEraseRefusalKind::GivenWordsRemain
    ));

    assert_eq!(
        home.take_back_all(home.person, selection).await?.sentences,
        2
    );
    assert!(home.given_words(home.person, selection).await?.is_empty());
    assert_eq!(
        home.erase_all_pages(home.person, selection, TAKE_BACK)
            .await?,
        1
    );
    assert!(!home.memory_exists(turn_before_id).await?);
    assert!(home.memory_exists(turn_after_id).await?);

    for id in erased_decisions {
        let why = home.why(id).await?;
        assert_eq!(why_texts(&why), Vec::<&str>::new());
        assert_eq!(why["sentences"]["deleted"], 1);
        home.assert_decision_sentences_emptied(id).await?;
    }
    assert_eq!(
        why_texts(&home.why(kept_decisions.0).await?),
        ["Keep the beacon lit all night."]
    );
    assert_eq!(
        why_texts(&home.why(kept_decisions.1).await?),
        ["Test the foghorn each Monday."]
    );
    Ok(())
}

/// Deletion takes the person's exclusive fence first, then the conversation
/// advisory lock (`proxiima-conversation:<owner>:<id>`), then
/// `decision_sentence_original` (`t, slot`), then `decision_sentence` (`slot`),
/// so an erase running beside a turn arriving in the same conversation
/// serializes in both orders without deadlock.
#[tokio::test]
async fn conversation_deletion_serializes_against_turn_arriving_in_same_conversation() -> TestResult
{
    let home = ErasedHome::new("proxiima_erased_conv_lock").await?;
    let admin = home.admin().await?;

    Box::pin(assert_erase_first_holds_conv_lock_before_turn(
        &home, &admin,
    ))
    .await?;
    Box::pin(assert_turn_first_then_erase_serializes(&home, &admin)).await?;

    admin.close().await;
    home.shutdown().await;
    Ok(())
}

async fn wait_for_locks(
    admin: &sqlx::PgPool,
    target: i64,
    early_done: &std::sync::atomic::AtomicBool,
    early_err: &str,
) -> TestResult {
    for _ in 0..500 {
        if early_done.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(early_err.into());
        }
        if waiting_locks(admin).await? >= target {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    Err(format!("expected at least {target} waiting locks").into())
}

async fn assert_erase_first_holds_conv_lock_before_turn(
    home: &ErasedHome,
    admin: &sqlx::PgPool,
) -> TestResult {
    let turn_before = handle_str(
        &home
            .call(
                SINGLE,
                turn_args("lock-before", CONVERSATION, "Turn before erase.", None),
            )
            .await?,
    )?;
    let (decision_id, decision_slot) = home
        .record_noted("Lock order decision", "Noted before erase.")
        .await?;
    let erasure = home.begin_erase(home.person, CONVERSATION).await?;
    let selection = until_selection(CONVERSATION, erasure);

    let mut gate = admin.begin().await?;
    sqlx::query(
        "SELECT pg_advisory_xact_lock(
                    hashtextextended('proxiima-conversation:' || $1::uuid || ':' || $2::text, 0))",
    )
    .bind(home.person.into_inner())
    .bind(CONVERSATION)
    .execute(gate.as_mut())
    .await?;

    let erase_done = std::sync::atomic::AtomicBool::new(false);
    let turn_done = std::sync::atomic::AtomicBool::new(false);
    let started = tokio::sync::Notify::new();
    let erased_count = std::sync::OnceLock::new();
    let arriving_id = std::sync::OnceLock::new();
    let (erase_res, turn_res, gate_res) = tokio::join!(
        Box::pin(async {
            let count = home.erase_all_pages(home.person, &selection, LEAVE).await?;
            erase_done.store(true, std::sync::atomic::Ordering::SeqCst);
            erased_count.set(count).expect("erased count once");
            TestResult::Ok(())
        }),
        Box::pin(async {
            started.notified().await;
            let reply = home
                .call(
                    SINGLE,
                    turn_args("lock-arriving", CONVERSATION, "Arriving turn.", None),
                )
                .await?;
            turn_done.store(true, std::sync::atomic::Ordering::SeqCst);
            arriving_id
                .set(memory_id(&reply)?)
                .expect("arriving id once");
            TestResult::Ok(())
        }),
        async {
            wait_for_locks(
                admin,
                1,
                &erase_done,
                "erase did not wait on the conversation advisory lock",
            )
            .await?;
            started.notify_one();
            wait_for_locks(
                admin,
                2,
                &turn_done,
                "arriving turn did not wait behind erase exclusive fence",
            )
            .await?;
            gate.commit().await?;
            TestResult::Ok(())
        }
    );
    erase_res?;
    turn_res?;
    gate_res?;

    assert_eq!(*erased_count.get().expect("erased count"), 1);
    assert!(!home.memory_exists(&turn_before).await?);
    let arriving_id = *arriving_id.get().expect("arriving id");
    assert!(arriving_id.into_inner() > erasure.until.into_inner());
    assert!(
        home.memory_exists(&arriving_id.into_inner().to_string())
            .await?
    );
    let why = home.why(&decision_id).await?;
    assert_eq!(why_texts(&why), Vec::<&str>::new());
    assert_eq!(why["sentences"]["deleted"], 1);
    home.assert_sentence_emptied(&decision_slot).await?;
    Ok(())
}

async fn assert_turn_first_then_erase_serializes(
    home: &ErasedHome,
    admin: &sqlx::PgPool,
) -> TestResult {
    let conv = "codex/harbour-turn-first";
    let pre_id = handle_str(
        &home
            .call(SINGLE, turn_args("tf-pre", conv, "Pre-yes turn.", None))
            .await?,
    )?;
    let erasure = home.begin_erase(home.person, conv).await?;
    let selection = until_selection(conv, erasure);

    stop_at!(admin, "utterance_v1", "INSERT");
    let post_id = std::sync::OnceLock::new();
    let erased = std::sync::OnceLock::new();
    Box::pin(run_beside(
        admin,
        async {
            let reply = home
                .call(SINGLE, turn_args("tf-post", conv, "Post-yes turn.", None))
                .await?;
            post_id.set(memory_id(&reply)?).expect("post id once");
            Ok(())
        },
        async {
            let count = home.erase_all_pages(home.person, &selection, LEAVE).await?;
            erased.set(count).expect("erased once");
            Ok(())
        },
    ))
    .await?;
    sqlx::query("DROP TRIGGER stop_erased_here ON proxiima_core.utterance_v1")
        .execute(admin)
        .await?;

    assert_eq!(*erased.get().expect("erased"), 1);
    assert!(!home.memory_exists(&pre_id).await?);
    let post_id = *post_id.get().expect("post id");
    assert!(post_id.into_inner() > erasure.until.into_inner());
    assert!(
        home.memory_exists(&post_id.into_inner().to_string())
            .await?
    );
    assert_erased_reply(
        &home
            .call(SINGLE, turn_args("tf-pre", conv, "Pre-yes turn.", None))
            .await?,
    );
    Ok(())
}

async fn mark_late_proof(home: &ErasedHome, turn: MemoryId, slot_ids: &[&str]) -> TestResult {
    let admin = home.admin().await?;
    let slots: Vec<Uuid> = slot_ids
        .iter()
        .copied()
        .map(Uuid::parse_str)
        .collect::<Result<_, _>>()?;
    sqlx::query(
        "UPDATE proxiima_core.decision_sentence_original
            SET proof = 'proven', turn = $1, said_at = now()
          WHERE slot = ANY($2::uuid[])",
    )
    .bind(turn.into_inner())
    .bind(&slots)
    .execute(&admin)
    .await?;
    sqlx::query(
        "UPDATE proxiima_core.decision_sentence
            SET proof = 'proven', said_at = now()
          WHERE slot = ANY($1::uuid[]) AND words IS NOT NULL",
    )
    .bind(&slots)
    .execute(&admin)
    .await?;
    admin.close().await;
    Ok(())
}

/// A sentence noted with `conversation_id` before `until` whose late proof
/// sets a `turn` standing past `until` (`noted_in < until <= turn`) is judged
/// by `LEAST(turn, noted_in) = noted_in < until`: `given_words_of`,
/// `take_back_given_words` and `erase_conversation_turns` all select and erase
/// the sentence, while the post-bound turn itself stays.
#[tokio::test]
async fn late_turn_past_bound_still_erases_sentence_noted_before_bound() -> TestResult {
    let home = ErasedHome::new("proxiima_erased_late_proof").await?;

    let (shared_id, shared_slot) = home
        .record_noted("Dock gate locks at nine", "Lock the dock gate at nine.")
        .await?;
    home.transfer_to_group(&shared_id).await?;
    home.give_slots(std::slice::from_ref(&shared_slot)).await?;
    let (private_id, private_slot) = home
        .record_noted("Keep spare rope dry", "Store spare rope under cover.")
        .await?;

    let erasure = home.begin_erase(home.person, CONVERSATION).await?;
    let selection = until_selection(CONVERSATION, erasure);
    let turn_after = memory_id(
        &home
            .call(
                SINGLE,
                turn_args(
                    "late-turn-after",
                    CONVERSATION,
                    "Lock the dock gate at nine. Store spare rope under cover.",
                    None,
                ),
            )
            .await?,
    )?;
    assert!(turn_after.into_inner() > erasure.until.into_inner());
    mark_late_proof(&home, turn_after, &[&shared_slot, &private_slot]).await?;

    let shared_ids: Vec<String> = home
        .given_words(home.person, &selection)
        .await?
        .iter()
        .map(|d| d.handle.into_inner().to_string())
        .collect();
    assert_eq!(shared_ids, [shared_id.as_str()]);

    let refused = home
        .erase_page(home.person, selection.clone(), TAKE_BACK)
        .await;
    assert!(matches!(
        refused,
        Err(SeriesEraseError::Refused(ref r)) if r.kind == SeriesEraseRefusalKind::GivenWordsRemain
    ));

    assert_eq!(
        home.take_back_all(home.person, &selection).await?.sentences,
        1
    );
    assert!(home.given_words(home.person, &selection).await?.is_empty());
    assert_eq!(
        home.erase_all_pages(home.person, &selection, TAKE_BACK)
            .await?,
        0
    );
    assert!(
        home.memory_exists(&turn_after.into_inner().to_string())
            .await?
    );
    for id in [&shared_id, &private_id] {
        let why = home.why(id).await?;
        assert_eq!(why_texts(&why), Vec::<&str>::new());
        assert_eq!(why["sentences"]["deleted"], 1);
    }
    home.assert_sentence_emptied(&shared_slot).await?;
    home.assert_sentence_emptied(&private_slot).await?;

    home.shutdown().await;
    Ok(())
}

async fn share_private_correction_noting(
    home: &ErasedHome,
    words: &str,
) -> TestResult<(String, String)> {
    let base = handle_str(
        &home
            .call(DECIDE, json!({"statement": "Harbour night policy"}))
            .await?,
    )?;
    home.call(
        "core_share",
        json!({
            "action": "share",
            "decision": base,
            "give": [],
            "to": home.group.into_inner(),
        }),
    )
    .await?;
    let made = home
        .call(
            DECIDE,
            json!({
                "statement": "Harbour night policy revised",
                "supersedes": base,
                "rests_on": [{
                    "said": words,
                    "speaker": "person",
                    "conversation_id": CONVERSATION,
                }],
            }),
        )
        .await?;
    let private_id = handle_str(&made)?;
    let slot = slot_of(&made, 0)?;
    let shared = home
        .call(
            "core_share",
            json!({
                "action": "share",
                "decision": private_id,
                "give": [slot],
                "to": home.group.into_inner(),
            }),
        )
        .await?;
    let joined_id = handle_str(&shared)?;
    assert_ne!(joined_id, private_id);
    assert!(
        !home.memory_exists(&private_id).await?,
        "sharing a private correction erases its noting version"
    );
    Ok((joined_id, slot))
}

/// A sentence whose noting version a share erased (`noted_in` names a version
/// that no longer exists) is proven late by a turn arriving after the yes, and
/// then its conversation is erased below `until`: the sentence is emptied
/// (including `noted_by` and `noted_via`) without joining on `noted_in`, while
/// a sentence said after the yes stays.
#[tokio::test]
async fn late_proof_after_share_erased_noting_version_still_erases_sentence_and_keeps_post_yes()
-> TestResult {
    let home = ErasedHome::new("proxiima_erased_share_late_proof").await?;
    let (joined_id, slot_before) = Box::pin(share_private_correction_noting(
        &home,
        "Seal the breakwater at midnight.",
    ))
    .await?;

    let erasure = home.begin_erase(home.person, CONVERSATION).await?;
    let selection = until_selection(CONVERSATION, erasure);

    // A turn arriving right after the yes proves `slot_before` late (even
    // though `noted_in` no longer exists), and a second post-yes turn grounds
    // a decision said after the yes.
    let ts_late = format_ts(erasure.said_until + time::Duration::seconds(1))?;
    let turn_late = memory_id(
        &home
            .call(
                SINGLE,
                turn_args(
                    "share-late-1",
                    CONVERSATION,
                    "Seal the breakwater at midnight.",
                    Some(&ts_late),
                ),
            )
            .await?,
    )?;
    assert!(turn_late.into_inner() > erasure.until.into_inner());
    let why_before_erase = home.why(&joined_id).await?;
    assert_eq!(why_before_erase["sentences"]["items"][0]["proof"], "proven");

    let ts_after = format_ts(erasure.said_until + time::Duration::seconds(2))?;
    let turn_after_id = handle_str(
        &home
            .call(
                SINGLE,
                turn_args(
                    "share-after-2",
                    CONVERSATION,
                    "Keep the lighthouse lit.",
                    Some(&ts_after),
                ),
            )
            .await?,
    )?;
    let decision_after_id = home
        .record_shared_proven(
            &turn_after_id,
            "lighthouse lit",
            "Lighthouse stays lit all night",
        )
        .await?;

    Box::pin(assert_share_late_proof_erase(
        &home,
        &selection,
        &joined_id,
        &slot_before,
        &decision_after_id,
        &turn_after_id,
    ))
    .await?;

    home.shutdown().await;
    Ok(())
}

async fn assert_share_late_proof_erase(
    home: &ErasedHome,
    selection: &SeriesSelection,
    joined_id: &str,
    slot_before: &str,
    decision_after_id: &str,
    turn_after_id: &str,
) -> TestResult {
    let shared_ids: Vec<String> = home
        .given_words(home.person, selection)
        .await?
        .iter()
        .map(|d| d.handle.into_inner().to_string())
        .collect();
    assert_eq!(shared_ids, [joined_id]);

    assert_eq!(
        home.take_back_all(home.person, selection).await?.sentences,
        1
    );
    assert!(home.given_words(home.person, selection).await?.is_empty());
    assert_eq!(
        home.erase_all_pages(home.person, selection, TAKE_BACK)
            .await?,
        0
    );

    let why_erased = home.why(joined_id).await?;
    assert_eq!(why_texts(&why_erased), Vec::<&str>::new());
    assert_eq!(why_erased["sentences"]["deleted"], 1);
    home.assert_sentence_emptied(slot_before).await?;

    assert!(home.memory_exists(turn_after_id).await?);
    assert_eq!(
        why_texts(&home.why(decision_after_id).await?),
        ["Keep the lighthouse lit."]
    );
    Ok(())
}

/// Repeating an earlier `ConversationErasure` after a later yes on the same
/// conversation never moves either `until_t` or `said_until` backward, and a
/// turn said between the two yeses is still answered as erased.
#[tokio::test]
async fn erased_conversation_never_moves_back_on_repeated_earlier_yes() -> TestResult {
    let home = ErasedHome::new("proxiima_erased_never_back").await?;
    let _ = Box::pin(home.call(
        SINGLE,
        turn_args("nb-1", CONVERSATION, "First message before yes 1.", None),
    ))
    .await?;
    let yes1 = home.begin_erase(home.person, CONVERSATION).await?;
    assert_eq!(
        Box::pin(home.erase_all_pages(home.person, &until_selection(CONVERSATION, yes1), LEAVE))
            .await?,
        1
    );

    // Store a post-yes-1 turn before yes 2 so yes 2's id and database
    // `clock_timestamp()` both stand strictly after yes 1's.
    let _ = Box::pin(home.call(
        SINGLE,
        turn_args(
            "nb-2",
            CONVERSATION,
            "Message between yes 1 and yes 2.",
            None,
        ),
    ))
    .await?;
    let yes2 = home.begin_erase(home.person, CONVERSATION).await?;
    assert!(yes2.until.into_inner() > yes1.until.into_inner());
    let gap_us = (yes2.said_until - yes1.said_until).whole_microseconds();
    assert!(
        gap_us >= 2,
        "yes 2 must follow yes 1 on the database clock (gap_us={gap_us})"
    );
    let between = yes1.said_until + time::Duration::microseconds(i64::try_from(gap_us / 2)?);
    assert!(between > yes1.said_until && between < yes2.said_until);
    assert_eq!(
        Box::pin(home.erase_all_pages(home.person, &until_selection(CONVERSATION, yes2), LEAVE))
            .await?,
        1
    );

    // Repeat yes 1 with the exact value yes 1 returned (as a host does after a
    // restore). Both stored columns must keep yes 2's values.
    assert_eq!(
        Box::pin(home.erase_all_pages(home.person, &until_selection(CONVERSATION, yes1), LEAVE))
            .await?,
        0
    );

    let admin = home.admin().await?;
    let (stored_until, stored_said_until): (Uuid, time::OffsetDateTime) = sqlx::query_as(
        "SELECT until_t, said_until FROM proxiima_core.erased_conversation
          WHERE owner_id = $1 AND conversation_id = $2",
    )
    .bind(home.person.into_inner())
    .bind(CONVERSATION)
    .fetch_one(&admin)
    .await?;
    admin.close().await;

    assert_eq!(
        stored_until,
        yes2.until.into_inner(),
        "until_t must never move back to yes 1"
    );
    assert_eq!(
        stored_said_until, yes2.said_until,
        "said_until must never move back to yes 1"
    );

    let between_ts = format_ts(between)?;
    assert_erased_reply(
        &Box::pin(home.call(
            SINGLE,
            turn_args(
                "nb-between",
                CONVERSATION,
                "Late arrival said between yes 1 and yes 2.",
                Some(&between_ts),
            ),
        ))
        .await?,
    );

    home.shutdown().await;
    Ok(())
}

async fn rls_visible_erased_counts(
    runtime: &sqlx::PgPool,
    owner: OwnerId,
) -> TestResult<(i64, i64)> {
    let mut tx = runtime.begin().await?;
    sqlx::query(
        "SELECT set_config('app.proxiima_scope', 'owner', true),
                set_config('app.owner', $1, true)",
    )
    .bind(format!("{{{}}}", owner.into_inner()))
    .execute(tx.as_mut())
    .await?;
    let convs: i64 = sqlx::query_scalar("SELECT count(*) FROM proxiima_core.erased_conversation")
        .fetch_one(tx.as_mut())
        .await?;
    let keys: i64 = sqlx::query_scalar("SELECT count(*) FROM proxiima_core.erased_utterance_key")
        .fetch_one(tx.as_mut())
        .await?;
    Ok((convs, keys))
}

fn assert_rls_violation(result: Result<sqlx::postgres::PgQueryResult, sqlx::Error>, label: &str) {
    match result {
        Err(sqlx::Error::Database(db_err)) => {
            assert_eq!(
                db_err.code().as_deref(),
                Some("42501"),
                "{label}: expected RLS SQLSTATE 42501, got {db_err}"
            );
        }
        Err(other) => panic!("{label}: expected database RLS error 42501, got {other}"),
        Ok(done) => panic!(
            "{label}: owner-scoped write must be refused by RLS, affected {} row(s)",
            done.rows_affected()
        ),
    }
}

const SET_OWNER_WRITE_SCOPE: &str = "SELECT set_config('app.proxiima_scope', 'owner', true),
                                            set_config('app.owner', $1, true),
                                            set_config('app.write_owner', $1, true)";

async fn assert_owner_rls_inserts_refused(
    runtime: &sqlx::PgPool,
    owner: OwnerId,
    erasure: ConversationErasure,
) -> TestResult {
    let owner_array = format!("{{{}}}", owner.into_inner());

    let mut tx = runtime.begin().await?;
    sqlx::query(SET_OWNER_WRITE_SCOPE)
        .bind(&owner_array)
        .execute(tx.as_mut())
        .await?;
    let insert_conv = sqlx::query(
        "INSERT INTO proxiima_core.erased_conversation
             (owner_id, conversation_id, until_t, said_until)
         VALUES ($1, 'codex/forged', $2, $3)",
    )
    .bind(owner.into_inner())
    .bind(erasure.until.into_inner())
    .bind(erasure.said_until)
    .execute(tx.as_mut())
    .await;
    assert_rls_violation(insert_conv, "INSERT into erased_conversation");
    tx.rollback().await?;

    let mut tx = runtime.begin().await?;
    sqlx::query(SET_OWNER_WRITE_SCOPE)
        .bind(&owner_array)
        .execute(tx.as_mut())
        .await?;
    let insert_key = sqlx::query(
        "INSERT INTO proxiima_core.erased_utterance_key (owner_id, source_id, key_digest)
         VALUES ($1, 'core/utterance', 'r:forged')",
    )
    .bind(owner.into_inner())
    .execute(tx.as_mut())
    .await;
    assert_rls_violation(insert_key, "INSERT into erased_utterance_key");
    tx.rollback().await?;
    Ok(())
}

async fn assert_owner_rls_updates_refused(
    runtime: &sqlx::PgPool,
    owner: OwnerId,
    erasure: ConversationErasure,
) -> TestResult {
    let owner_array = format!("{{{}}}", owner.into_inner());

    let mut tx = runtime.begin().await?;
    sqlx::query(SET_OWNER_WRITE_SCOPE)
        .bind(&owner_array)
        .execute(tx.as_mut())
        .await?;
    let update_conv = sqlx::query("UPDATE proxiima_core.erased_conversation SET until_t = $1")
        .bind(Uuid::nil())
        .execute(tx.as_mut())
        .await;
    match update_conv {
        Ok(done) => assert_eq!(
            done.rows_affected(),
            0,
            "owner-scoped UPDATE on erased_conversation must affect 0 rows"
        ),
        Err(err) => assert_rls_violation(Err(err), "UPDATE on erased_conversation"),
    }
    let update_key =
        sqlx::query("UPDATE proxiima_core.erased_utterance_key SET key_digest = 'r:tampered'")
            .execute(tx.as_mut())
            .await;
    match update_key {
        Ok(done) => assert_eq!(
            done.rows_affected(),
            0,
            "owner-scoped UPDATE on erased_utterance_key must affect 0 rows"
        ),
        Err(err) => assert_rls_violation(Err(err), "UPDATE on erased_utterance_key"),
    }
    tx.commit().await?;

    // Positive verification: original row values remain intact.
    let mut tx = runtime.begin().await?;
    sqlx::query(
        "SELECT set_config('app.proxiima_scope', 'owner', true),
                set_config('app.owner', $1, true)",
    )
    .bind(&owner_array)
    .execute(tx.as_mut())
    .await?;
    let stored_until: Uuid =
        sqlx::query_scalar("SELECT until_t FROM proxiima_core.erased_conversation")
            .fetch_one(tx.as_mut())
            .await?;
    let stored_digest: String =
        sqlx::query_scalar("SELECT key_digest FROM proxiima_core.erased_utterance_key")
            .fetch_one(tx.as_mut())
            .await?;
    assert_eq!(stored_until, erasure.until.into_inner());
    assert_ne!(stored_digest, "r:tampered");
    Ok(())
}

/// Row-level security policies on `erased_conversation` and
/// `erased_utterance_key` isolate owners on unfiltered `SELECT` under the
/// runtime role (with a positive control for the space's own reader) and
/// refuse direct owner-scoped `INSERT` and `UPDATE`.
#[tokio::test]
async fn erased_conversation_and_key_row_policies_isolate_owners_and_refuse_owner_writes()
-> TestResult {
    let home = ErasedHome::new("proxiima_erased_rls_policies").await?;
    let _ = Box::pin(home.call(
        SINGLE,
        turn_args("rls-1", CONVERSATION, "Turn erased for RLS test.", None),
    ))
    .await?;
    let erasure = home.begin_erase(home.person, CONVERSATION).await?;
    assert_eq!(
        Box::pin(home.erase_all_pages(home.person, &until_selection(CONVERSATION, erasure), LEAVE))
            .await?,
        1
    );

    let runtime = sqlx::PgPool::connect(home.split_db.runtime_url()).await?;

    // Positive control: the space's own reader sees both rows without an owner filter.
    assert_eq!(
        rls_visible_erased_counts(&runtime, home.person).await?,
        (1, 1),
        "reader of the erased space must see its own rows"
    );
    // Isolation: another owner's unfiltered SELECT sees nothing in either table.
    assert_eq!(
        rls_visible_erased_counts(&runtime, home.other).await?,
        (0, 0),
        "another owner must see no rows in erased_conversation or erased_utterance_key"
    );

    Box::pin(assert_owner_rls_inserts_refused(
        &runtime,
        home.person,
        erasure,
    ))
    .await?;
    Box::pin(assert_owner_rls_updates_refused(
        &runtime,
        home.person,
        erasure,
    ))
    .await?;

    runtime.close().await;
    home.shutdown().await;
    Ok(())
}
