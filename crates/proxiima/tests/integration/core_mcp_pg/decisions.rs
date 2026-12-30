//! A decision keeps the exact sentences it rests on, and nobody but their
//! sayer reads one that was not given (`Proxiima.Decisions`).

use super::goal_evidence_kinds::{Env, handle_of};
use super::{
    AuthPath, AuthzContext, CoreMcpErrorKind, GroupId, OwnerId, ResolvedAuthz, Role, UserId, Uuid,
    verified,
};
use proxiima::spiice::{EraseMode, SeriesSelection, SidecarAtom};
use proxiima::{NeighborEdges, SearchReadRequest};
use proxiima_core::verbs::query::{MemorySearchRequest, MemorySearchScope, SearchMode};
use proxiima_core::{
    FactPayload as _, MemoryId, OwnerExportTarget, SchemaId, UtteranceV1, WriterAttribution,
};
use serde_json::{Value, json};

#[path = "decision_arrival.rs"]
mod arrival;
pub(super) mod erase_cause;

pub(super) type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

pub(super) const DECIDE: &str = "core_decide";
pub(super) const QUEUE: &str = "At nine there were forty people outside.";
pub(super) const FIFTEEN: &str = "Make it 15.";
pub(super) const SLOTS: &str = "Pickup slots are 15 minutes";
pub(super) const CONVERSATION: &str = "codex/7f3a";
pub(super) const ORIGINALS: &str = "SELECT count(*) FROM proxiima_core.decision_sentence_original";

/// The mark of a deleted sentence, in both rows of the slot $1.
const EMPTIED: [&str; 2] = [
    "UPDATE proxiima_core.decision_sentence
        SET words = NULL, speaker = NULL, proof = NULL, said_at = NULL, tool = NULL,
            answers = NULL, recorded_apart = NULL, \"position\" = NULL
      WHERE slot = $1",
    "UPDATE proxiima_core.decision_sentence_original
        SET words = NULL, speaker = NULL, proof = NULL, said_at = NULL, tool = NULL,
            answers = NULL, recorded_apart = NULL, place = NULL,
            turn = NULL, conversation_id = NULL, noted_by = NULL, noted_via = NULL
      WHERE slot = $1",
];

/// A person with a space of their own, a group they run and a colleague.
pub(super) struct Shop {
    pub(super) env: Env,
    pub(super) person: OwnerId,
    pub(super) me: ResolvedAuthz,
    pub(super) group: OwnerId,
    pub(super) colleague: OwnerId,
    pub(super) theirs: ResolvedAuthz,
}

pub(super) fn someone() -> OwnerId {
    OwnerId::from(UserId::new(Uuid::now_v7()))
}

impl Shop {
    pub(super) async fn new(prefix: &str) -> TestResult<Self> {
        Self::with_roles(prefix, Role::admin(), Role::admin()).await
    }

    /// A shop whose person and colleague hold these roles in the group.
    pub(super) async fn with_roles(prefix: &str, mine: Role, others: Role) -> TestResult<Self> {
        Self::in_env(Env::erasable(prefix).await?, mine, others).await
    }

    pub(super) async fn in_env(env: Env, mine: Role, others: Role) -> TestResult<Self> {
        let (person, colleague) = (env.owner, someone());
        let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
        let me = env.stored_in(person, group, mine).await?;
        let theirs = env.stored_in(colleague, group, others).await?;
        Ok(Self {
            env,
            person,
            me,
            group,
            colleague,
            theirs,
        })
    }

    pub(super) async fn call(&self, tool: &str, args: Value) -> TestResult<Value> {
        Ok(self
            .env
            .call_as_member(self.person, &self.me, tool, args)
            .await?)
    }

    /// Every answer that shows these two memories without all the reasons of a
    /// decision, with the field that names each one's version.
    async fn shown_memories(
        &self,
        reader: &ResolvedAuthz,
        decision: &str,
        note: &str,
    ) -> TestResult<Vec<(&'static str, Vec<Value>)>> {
        let list = |answer: &Value, name: &str| -> TestResult<Vec<Value>> {
            Ok(answer[name].as_array().ok_or("a list")?.clone())
        };
        let ask = async |tool: &str, args: Value| {
            self.env
                .call_as_member(self.person, reader, tool, args)
                .await
        };
        let read = async |uri: String| self.env.read_as_member(self.person, reader, &uri).await;
        let mut shown = Vec::new();
        let query = json!({"query": "pickup slots"});
        for args in [query.clone(), json!({"subjects": [decision, note]})] {
            let recalled = ask("core_recall", args).await?;
            shown.push(("handle", list(&recalled, "sketches")?));
        }
        for args in [query, json!({"include_body": true, "order": "recency"})] {
            let found = ask("core_search_memories", args).await?;
            shown.push(("memory", list(&found, "memories")?));
        }
        let both = read(format!("proxiima://memories?ids={decision},{note}")).await?;
        shown.push(("memory", list(&both, "memories")?));
        let mut each = Vec::new();
        for memory in [decision, note] {
            each.push(read(format!("proxiima://memory/{memory}")).await?);
        }
        shown.push(("memory", each));
        Ok(shown)
    }

    /// What a recall of `reader` shows as said of each of `decisions`.
    async fn recalled<const N: usize>(
        &self,
        (reader, authz): (OwnerId, &ResolvedAuthz),
        decisions: [&str; N],
    ) -> TestResult<[Option<Value>; N]> {
        let named = json!({"subjects": decisions.to_vec()});
        let packet = self
            .env
            .call_as_member(reader, authz, "core_recall", named)
            .await?;
        let sketches = packet["sketches"].as_array().ok_or("sketches")?;
        Ok(decisions.map(|decision| {
            let shown = sketches.iter().find(|sketch| sketch["handle"] == *decision);
            let shown = shown.unwrap_or_else(|| panic!("{decision} is not in {packet}"));
            shown.get("said").cloned()
        }))
    }

    pub(super) async fn colleague_calls(&self, tool: &str, args: Value) -> TestResult<Value> {
        Ok(self
            .env
            .call_as_member(self.colleague, &self.theirs, tool, args)
            .await?)
    }

    /// Store a turn of the conversation at minute `minute` and name it.
    pub(super) async fn turn(&self, speaker: &str, minute: u8, text: &str) -> TestResult<String> {
        self.turn_as(&self.me, speaker, minute, text).await
    }

    pub(super) async fn turn_as(
        &self,
        authz: &ResolvedAuthz,
        speaker: &str,
        minute: u8,
        text: &str,
    ) -> TestResult<String> {
        handle_of(
            &self
                .env
                .call_as_member(
                    self.person,
                    authz,
                    "core_record_utterance",
                    json!({
                        "conversation_id": CONVERSATION, "speaker": speaker, "text": text,
                        "observed_at": format!("2026-03-02T09:{minute:02}:00Z"),
                        "idempotency_key": format!("{minute}-{speaker}"),
                    }),
                )
                .await?,
        )
    }

    pub(super) async fn why(&self, decision: &str) -> TestResult<Value> {
        Ok(self
            .env
            .read_as_member(
                self.person,
                &self.me,
                &format!("proxiima://memory/{decision}/why"),
            )
            .await?)
    }

    pub(super) async fn colleague_why(&self, decision: &str) -> TestResult<Value> {
        Ok(self
            .env
            .read_as_member(
                self.colleague,
                &self.theirs,
                &format!("proxiima://memory/{decision}/why"),
            )
            .await?)
    }

    /// A decision with one proven and one noted sentence, and the turn of the
    /// proven one.
    pub(super) async fn slots(&self) -> TestResult<(Value, String)> {
        let turn = self
            .turn("user", 1, &format!("{QUEUE} It was cold."))
            .await?;
        let made = self
            .call(
                DECIDE,
                json!({"statement": SLOTS, "idempotency_key": "slots", "rests_on": [
                    {"turn": turn, "anchor": "forty people"},
                    {"said": FIFTEEN, "speaker": "person", "conversation_id": CONVERSATION},
                ]}),
            )
            .await?;
        Ok((made, turn))
    }

    pub(super) async fn give_to_group(&self, decision: &str) -> TestResult {
        self.call(
            "core_transfer",
            json!({"action": "transfer_to_owner", "entity": decision,
                   "to_owner": self.group.into_inner()}),
        )
        .await?;
        Ok(())
    }

    /// What the search of `reader` finds among decisions.
    pub(super) async fn found(
        &self,
        (reader, authz): (OwnerId, &ResolvedAuthz),
        query: &str,
    ) -> TestResult<Vec<String>> {
        let page = self
            .env
            .call_as_member(
                reader,
                authz,
                "core_search_memories",
                json!({"query": query, "schema_id": "core/decision-v1", "all_spaces": true}),
            )
            .await?;
        Ok(page["memories"]
            .as_array()
            .ok_or("memories")?
            .iter()
            .filter_map(|hit| hit["memory"].as_str().map(str::to_owned))
            .collect())
    }

    /// What a host's search over everything `authz` reads, Goal publications
    /// included, finds by the words of [`QUEUE`].
    pub(super) async fn found_by_words(&self, authz: &ResolvedAuthz) -> TestResult<Vec<String>> {
        let request = SearchReadRequest {
            search: MemorySearchRequest::matching(
                MemorySearchScope::Readable,
                "forty people outside".into(),
                SearchMode::Lexical,
                10,
            ),
            include_body: false,
            neighbor_edges: NeighborEdges::None,
        };
        let page = self.env.engine().search(authz, &request).await?;
        Ok(page
            .memories
            .iter()
            .map(|hit| hit.memory_id.into_inner().to_string())
            .collect())
    }

    /// Everything the export of `owner` says.
    pub(super) async fn export(&self, owner: OwnerId) -> TestResult<String> {
        let target = if owner == self.group {
            OwnerExportTarget::GroupOwner {
                group_id: self.group.as_group(),
            }
        } else {
            OwnerExportTarget::PersonalOwner {
                user_id: owner.as_user(),
            }
        };
        let mut out = Vec::new();
        self.env
            .engine()
            .export_owner(&self.env.system(), target, &mut out)
            .await?;
        Ok(String::from_utf8(out)?)
    }

    /// Every row of the decision tables that `owner` holds, as text, with the
    /// searched projection.
    pub(super) async fn rows(&self, owner: OwnerId) -> TestResult<String> {
        let admin = self.env.admin().await?;
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT to_jsonb(s)::text FROM proxiima_core.decision_sentence s WHERE owner_id = $1
             UNION ALL SELECT to_jsonb(o)::text FROM proxiima_core.decision_sentence_original o
                        WHERE owner_id = $1
             UNION ALL SELECT to_jsonb(d)::text || to_jsonb(p)::text
                         FROM proxiima_core.decision_v1 d
                         JOIN proxiima_core.projection p ON p.memory_id = d.t
                        WHERE p.owner_id = $1",
        )
        .bind(owner.into_inner())
        .fetch_all(&admin)
        .await?;
        admin.close().await;
        Ok(rows.join("\n"))
    }

    /// Leave the mark of a deleted sentence in both rows of `slot`.
    pub(super) async fn delete_sentence(&self, slot: &str) -> TestResult {
        let admin = self.env.admin().await?;
        for statement in EMPTIED {
            let done = sqlx::query(statement)
                .bind(Uuid::parse_str(slot)?)
                .execute(&admin)
                .await?;
            assert_eq!(done.rows_affected(), 1);
        }
        admin.close().await;
        Ok(())
    }

    /// The places of all originals, as an export writes them.
    async fn places(&self) -> TestResult<Vec<String>> {
        let admin = self.env.admin().await?;
        let places = sqlx::query_scalar(
            "SELECT encode(place, 'hex') FROM proxiima_core.decision_sentence_original",
        )
        .fetch_all(&admin)
        .await?;
        admin.close().await;
        Ok(places)
    }

    /// What the why read shows of a decision that rests on `quotes`: the
    /// index of a turn, words of it and the quote it answers. The turns
    /// `(speaker, time, text)` are stored in one batch.
    async fn order_of(
        &self,
        conversation: &str,
        turns: &[(&str, &str, &str)],
        quotes: &[(usize, &str, Option<usize>)],
    ) -> TestResult<Vec<String>> {
        let turns: Vec<_> = turns
            .iter()
            .enumerate()
            .map(|(at, (speaker, observed_at, text))| {
                json!({"conversation_id": conversation, "speaker": speaker, "text": text,
                       "observed_at": observed_at,
                       "idempotency_key": format!("{conversation}-{at}")})
            })
            .collect();
        let stored = self
            .call("core_record_utterance_batch", json!({"turns": turns}))
            .await?;
        let rests_on: Vec<_> = quotes
            .iter()
            .map(|(turn, anchor, answers)| {
                json!({"turn": stored["results"][turn]["handle"], "anchor": anchor,
                       "answers": answers})
            })
            .collect();
        let made = self
            .call(DECIDE, json!({"statement": SLOTS, "rests_on": rests_on}))
            .await?;
        let sentences = made["sentences"].as_array().ok_or("sentences")?;
        assert!(
            sentences.iter().all(|one| one["proof"] == "proven"),
            "{made}"
        );
        let why = self.why(&handle_of(&made)?).await?;
        assert!(
            sentences
                .iter()
                .map(|one| one["text"].as_str())
                .eq(texts(&why).into_iter().map(Some)),
            "the answer of the write has the order of the read: {made}"
        );
        Ok(texts(&why).into_iter().map(str::to_owned).collect())
    }

    /// The version the sentence was first noted in.
    pub(super) async fn noted_in(&self, slot: &str) -> TestResult<String> {
        let admin = self.env.admin().await?;
        let version: Uuid = sqlx::query_scalar(
            "SELECT noted_in FROM proxiima_core.decision_sentence_original WHERE slot = $1",
        )
        .bind(Uuid::parse_str(slot)?)
        .fetch_one(&admin)
        .await?;
        admin.close().await;
        Ok(version.to_string())
    }

    /// Every row about decisions that the row policies show `authz`, as text.
    pub(super) async fn rows_under_policies(&self, authz: &ResolvedAuthz) -> TestResult<String> {
        let runtime = self.env.runtime().await?;
        let scope = authz.owner_scope().ok_or("a sealed scope")?;
        let mut tx = proxiima_storage_pg::begin_owner_transaction(&runtime, scope).await?;
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT to_jsonb(d)::text FROM proxiima_core.decision_v1 d
             UNION ALL SELECT to_jsonb(g)::text FROM proxiima_core.decision_statement g
             UNION ALL SELECT to_jsonb(s)::text FROM proxiima_core.decision_sentence s
             UNION ALL SELECT to_jsonb(o)::text FROM proxiima_core.decision_sentence_original o
             UNION ALL SELECT to_jsonb(p)::text FROM proxiima_core.projection p
                        WHERE p.schema_id = 'core/decision-v1'",
        )
        .fetch_all(&mut *tx)
        .await?;
        tx.rollback().await?;
        runtime.close().await;
        Ok(rows.join("\n"))
    }

    /// Publish `memories` to a Goal and name a guest who reads them there.
    pub(super) async fn publish(&self, memories: &[&str]) -> TestResult<OwnerId> {
        let target = self
            .env
            .interpret("The queue is too long", memories[0])
            .await?;
        let goal = self
            .env
            .set_goal(&memories[..1], &target, "No queue on the 24th")
            .await?;
        let guest = someone();
        self.env
            .call(
                "core_goal",
                json!({"action": "grant_access", "goal": goal["goal_handle"],
                       "subject": guest.into_inner(), "read_ceiling": "Perspective",
                       "write_ceiling": "None", "works_goals": false, "manage": false}),
            )
            .await?;
        for memory in memories {
            self.env
                .call(
                    "core_goal",
                    json!({"action": "publish", "goal": goal["goal_handle"],
                           "memory": memory, "permitted_use": "Read"}),
                )
                .await?;
        }
        Ok(guest)
    }

    /// The proof a sentence of the person gets in a decision of its own.
    pub(super) async fn proof_of(&self, sentence: Value) -> TestResult<Value> {
        let made = self
            .call(DECIDE, json!({"statement": SLOTS, "rests_on": [sentence]}))
            .await?;
        Ok(made["sentences"][0]["proof"].clone())
    }

    /// The person in a session a host attests as `via`.
    fn session(&self, via: u128) -> ResolvedAuthz {
        let context = AuthzContext::for_subject_with_role(
            self.person.as_user(),
            [(self.group, Role::admin())],
            AuthPath::HostBearer,
        );
        verified(
            context
                .with_attested_writer(WriterAttribution {
                    by: self.person.into_inner(),
                    via: Some(Uuid::from_u128(via)),
                })
                .expect("a context no authentication sealed"),
        )
    }

    pub(super) async fn count(&self, sql: &'static str) -> TestResult<i64> {
        let admin = self.env.admin().await?;
        let count = sqlx::query_scalar(sql).fetch_one(&admin).await?;
        admin.close().await;
        Ok(count)
    }
}

pub(super) fn texts(why: &Value) -> Vec<&str> {
    why["sentences"]["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item["text"].as_str())
        .collect()
}

pub(super) fn slot(made: &Value, at: usize) -> String {
    made["sentences"][at]["sentence"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn codes(refused: &Value) -> Vec<&str> {
    assert_eq!(refused["recorded"], false, "{refused}");
    refused["refusals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|refusal| refusal["code"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn decision_why_shows_a_proven_and_a_noted_sentence() -> TestResult {
    let shop = Shop::new("proxiima_decision_why").await?;
    let (made, turn) = shop.slots().await?;
    let decision = handle_of(&made)?;
    assert_eq!(made["idempotent_replay"], false);
    let learned = shop
        .env
        .derive("The queue sets the slot", &decision)
        .await?;

    let why = shop.why(&decision).await?;
    assert_eq!(why["decision"]["statement"], SLOTS);
    assert_eq!(why["decision"]["visible_to"]["kind"], "person");
    assert_eq!(
        why["sentences"],
        json!({"state": "recorded", "not_readable": 0, "items": [
            {"text": QUEUE, "speaker": "person", "proof": "proven",
             "said_at": "2026-03-02T09:01:00Z", "tool": "codex",
             "sentence": slot(&made, 0), "given": false, "turn": turn,
             "conversation": CONVERSATION, "turn_stored": true},
            {"text": FIFTEEN, "speaker": "person", "proof": "noted",
             "said_at": null, "tool": null,
             "sentence": slot(&made, 1), "given": false, "turn": null,
             "conversation": CONVERSATION, "turn_stored": false},
        ]})
    );
    assert_eq!(why["replaced"], json!({"state": "none"}));
    assert_eq!(why["came_of"]["items"][0]["handle"], learned);
    assert_eq!(why["cut"], false);

    // The sentences reach neither the memory read nor a search hit.
    let read = shop
        .env
        .read(&format!("proxiima://memory/{decision}"))
        .await?;
    assert!(!read.to_string().contains("forty"), "{read}");
    for query in ["forty people outside", "pickup slots"] {
        let me = (shop.person, &shop.me);
        assert_eq!(shop.found(me, query).await?, [decision.as_str()], "{query}");
    }

    let other = shop.why(&learned).await?;
    assert_eq!(other["decision"], Value::Null);
    assert_eq!(other["sentences"], json!({"state": "not_a_decision"}));

    // Forgetting the turn keeps the sentence and says that the turn is gone.
    shop.call("core_forget", json!({"memory": turn})).await?;
    let after = shop.why(&decision).await?;
    assert_eq!(texts(&after), [QUEUE, FIFTEEN]);
    assert_eq!(after["sentences"]["items"][0]["turn_stored"], false);
    shop.env.shutdown().await;
    Ok(())
}

/// An answer that shows a decision names the resource that reads its reasons,
/// to a caller whose token reaches it, and a recall shows them the start.
#[tokio::test]
async fn decision_is_shown_with_the_address_of_its_reasons() -> TestResult {
    let shop = Shop::new("proxiima_decision_address").await?;
    let result: TestResult = async {
        let (made, _) = shop.slots().await?;
        let decision = handle_of(&made)?;
        let note = shop.env.remember("Pickup slots are on the board").await?;
        let address = json!(format!("proxiima://memory/{decision}/why"));
        let readers = [
            "core_recall",
            "core_search_memories",
            "resource:memory",
            "resource:memories",
        ];
        let limited =
            |palette: &[&str]| super::host_authz(&shop.person, super::palette_of(palette));
        let offered = limited(&[&readers[..], &["resource:memory-why"]].concat());
        let unoffered = limited(&readers);
        let said = json!([{"speaker": "person", "text": QUEUE},
                          {"speaker": "person", "text": FIFTEEN}]);
        for (reader, expected) in [(&shop.me, Some(&said)), (&unoffered, None)] {
            let [shown] = shop.recalled((shop.person, reader), [&decision]).await?;
            assert_eq!(shown.as_ref(), expected);
        }
        for (reader, expected) in [
            (&shop.me, Some(&address)),
            (&offered, Some(&address)),
            (&unoffered, None),
        ] {
            for (field, shown) in shop.shown_memories(reader, &decision, &note).await? {
                let named = |id: &str| {
                    shown
                        .iter()
                        .find(|memory| memory[field] == *id)
                        .ok_or_else(|| format!("{id} is not in {shown:?}"))
                };
                assert_eq!(named(&decision)?.get("why"), expected, "{shown:?}");
                assert_eq!(named(&note)?.get("why"), None, "{shown:?}");
            }
        }
        Ok(())
    }
    .await;
    shop.env.shutdown().await;
    result
}

/// A decision goes to the caller's own space, also from a session that works in
/// a group.
#[tokio::test]
async fn decision_in_the_session_of_a_group_stays_private() -> TestResult {
    let shop = Shop::new("proxiima_decision_session_group").await?;
    let decided = json!({"statement": SLOTS, "rests_on": [{"said": FIFTEEN, "speaker": "person"}]});
    let made = shop
        .env
        .call_as_member(shop.group, &shop.me, DECIDE, decided)
        .await?;
    let decision = handle_of(&made)?;
    assert_eq!(
        shop.why(&decision).await?["decision"]["visible_to"],
        json!({"kind": "person", "owner": shop.person.into_inner()})
    );
    assert!(shop.colleague_why(&decision).await.is_err());
    assert!(!shop.rows(shop.group).await?.contains(&decision));
    shop.env.shutdown().await;
    Ok(())
}

/// The turns a decision quotes age out, however the host names them, and the
/// decision keeps its sentences.
#[tokio::test]
async fn decision_keeps_its_sentences_when_its_turns_are_erased() -> TestResult {
    let shop = Shop::new("proxiima_decision_turns_erased").await?;
    for way in ["by id", "by conversation", "by age"] {
        let turn = shop.turn("user", 1, QUEUE).await?;
        let made = shop
            .call(
                DECIDE,
                json!({"statement": SLOTS, "rests_on": [{"turn": turn, "anchor": "forty"}]}),
            )
            .await?;
        let decision = handle_of(&made)?;
        let mut expected = shop.why(&decision).await?;
        assert_eq!(expected["sentences"]["items"][0]["turn_stored"], true);

        let erased = MemoryId::new(Uuid::parse_str(&turn)?);
        let selection = match way {
            "by id" => SeriesSelection::Ids(vec![erased]),
            "by conversation" => SeriesSelection::SidecarEquals {
                schema: SchemaId::new(UtteranceV1::SCHEMA_ID.into()),
                predicates: vec![(
                    "conversation_id".into(),
                    SidecarAtom::Text(CONVERSATION.into()),
                )],
            },
            _ => SeriesSelection::ConversationTurnsBefore {
                cutoff: time::OffsetDateTime::now_utc(),
                kept_conversations: Vec::new(),
            },
        };
        let engine = shop.env.engine();
        let mut unit = engine.system_unit_of_work(shop.env.system_authority())?;
        let receipt = unit
            .erase_conversation_turns(
                shop.person,
                selection,
                proxiima_core::EraseCause::Aged,
                EraseMode::Erase,
            )
            .await?;
        unit.commit().await?;
        assert_eq!(receipt.versions, [erased], "{way}");

        expected["sentences"]["items"][0]["turn_stored"] = json!(false);
        assert_eq!(shop.why(&decision).await?, expected, "{way}");
    }
    shop.env.shutdown().await;
    Ok(())
}

// `Proxiima.Decisions.a_move_out_of_a_personal_space_gives_nothing`.
#[tokio::test]
async fn decision_moved_to_a_group_leaves_no_word_handle_or_conversation() -> TestResult {
    let shop = Shop::new("proxiima_decision_moved").await?;
    let (made, turn) = shop.slots().await?;
    let decision = handle_of(&made)?;
    let places = shop.places().await?;
    assert_eq!(places.len(), 2);
    shop.give_to_group(&decision).await?;

    let (rows, export) = (shop.rows(shop.group).await?, shop.export(shop.group).await?);
    for place in &places {
        assert!(!rows.contains(place) && !export.contains(place), "{place}");
    }
    for text in [&rows, &export] {
        assert!(text.contains(&decision) && text.contains(SLOTS), "{text}");
        let hidden = [
            "forty",
            "Make it",
            &turn,
            CONVERSATION,
            "codex",
            "'cold'",
            "noted_in",
        ];
        for hidden in hidden {
            assert!(!text.contains(hidden), "{hidden} in {text}");
        }
    }
    let own = shop.export(shop.person).await?;
    assert!(own.contains("noted_in") && own.contains(QUEUE), "{own}");
    assert!(places.iter().all(|place| own.contains(place)), "{own}");
    // Blanked by the transaction that moved the decision, not by a later one.
    let late = shop
        .count(
            "SELECT count(*) FROM proxiima_core.decision_sentence s
               JOIN proxiima_core.memory m USING (t) WHERE s.xmin <> m.xmin",
        )
        .await?;
    assert_eq!(late, 0);

    let theirs = shop.colleague_why(&decision).await?;
    assert!(!theirs.to_string().contains("codex"), "{theirs}");
    assert_eq!(
        theirs["sentences"],
        json!({"state": "recorded", "not_readable": 2, "items": []})
    );
    assert_eq!(theirs["decision"]["visible_to"]["kind"], "group");
    let colleague = (shop.colleague, &shop.theirs);
    // `Proxiima.Decisions.foundByWords`.
    for reader in [colleague, (shop.person, &shop.me)] {
        assert!(shop.found(reader, "forty people outside").await?.is_empty());
    }
    assert_eq!(
        shop.found(colleague, "pickup slots").await?,
        [decision.as_str()]
    );

    // The sayer still reads their own sentences, and that the group has none.
    assert_eq!(shop.recalled(colleague, [&decision]).await?, [None]);
    let [recalled] = shop.recalled((shop.person, &shop.me), [&decision]).await?;
    assert_eq!(recalled.ok_or("said")?[0]["text"], QUEUE);
    let mine = shop.why(&decision).await?;
    assert_eq!(texts(&mine), [QUEUE, FIFTEEN]);
    assert_eq!(mine["sentences"]["items"][0]["given"], false);
    assert_eq!(mine["sentences"]["items"][0]["turn"], turn);

    // A colleague who takes the group's memories home gets no word either.
    shop.env
        .engine()
        .move_group_to_personal(&shop.theirs, shop.group.as_group())
        .await?;
    let (rows, export) = (
        shop.rows(shop.colleague).await?,
        shop.export(shop.colleague).await?,
    );
    for text in [&rows, &export] {
        assert!(text.contains(&decision), "{text}");
        for hidden in ["forty", "Make it", turn.as_str(), CONVERSATION] {
            assert!(!text.contains(hidden), "{hidden} in {text}");
        }
    }
    assert_eq!(
        shop.colleague_why(&decision).await?["sentences"],
        json!({"state": "recorded", "not_readable": 2, "items": []})
    );
    shop.env.shutdown().await;
    Ok(())
}

// `Proxiima.Decisions.a_write_without_a_share_changes_nothing_a_group_reads`.
#[tokio::test]
async fn decision_correction_of_a_groups_version_stays_private() -> TestResult {
    let shop = Shop::new("proxiima_decision_correction").await?;
    let (made, _) = shop.slots().await?;
    let decision = handle_of(&made)?;
    shop.give_to_group(&decision).await?;
    let before = (
        shop.colleague_why(&decision).await?,
        shop.rows(shop.group).await?,
        shop.found((shop.colleague, &shop.theirs), "pickup").await?,
    );

    let corrected = shop
        .call(
            DECIDE,
            json!({"statement": "Pickup slots are 20 minutes", "supersedes": decision,
                   "rests_on": [{"said": "Fifteen is too tight.", "speaker": "person"}]}),
        )
        .await?;
    assert_eq!(corrected["corrects"], decision, "{corrected}");
    assert_eq!(corrected["private"], true);
    assert_eq!(corrected.get("superseded"), None);
    assert_eq!(corrected.get("before_you_answer"), None);
    assert_eq!(corrected["sentences"].as_array().unwrap().len(), 3);
    let correction = handle_of(&corrected)?;

    let after = (
        shop.colleague_why(&decision).await?,
        shop.rows(shop.group).await?,
        shop.found((shop.colleague, &shop.theirs), "pickup").await?,
    );
    assert_eq!(before, after, "the group reads nothing new");
    assert!(shop.colleague_why(&correction).await.is_err());

    let group_version = shop.why(&decision).await?;
    assert_eq!(
        group_version["decision"]["your_correction"],
        json!({"handle": correction, "statement": "Pickup slots are 20 minutes"})
    );
    let own = shop.why(&correction).await?;
    assert_eq!(
        own["decision"]["corrects"],
        json!({"handle": decision, "is_head": true})
    );
    assert_eq!(texts(&own).len(), 3);
    assert_eq!(own["sentences"]["not_readable"], 0);

    // A guest of the correction is not told which version it corrects.
    let guest = shop.publish(&[&correction]).await?;
    let uri = format!("proxiima://memory/{correction}/why");
    let shown = shop.env.read_as(guest, &uri).await?;
    assert_eq!(
        shown["decision"]["statement"],
        "Pickup slots are 20 minutes"
    );
    assert!(!shown.to_string().contains(&decision), "{shown}");
    let guest = super::space_authz(guest, vec![guest], Role::viewer());
    let rows = shop.rows_under_policies(&guest).await?;
    assert!(
        rows.contains(&correction) && !rows.contains(&decision),
        "{rows}"
    );

    // A colleague's correction carries the sentences nobody gave them as a
    // bare count.
    let theirs = shop
        .colleague_calls(
            DECIDE,
            json!({"statement": "Pickup slots are 30 minutes", "supersedes": decision}),
        )
        .await?;
    assert_eq!(theirs["sentences"], json!([]));
    let theirs = shop.colleague_why(&handle_of(&theirs)?).await?;
    assert_eq!(theirs["sentences"]["not_readable"], 2);
    assert_eq!(texts(&theirs), [""; 0]);
    shop.env.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn decision_correction_keeps_sentences_and_needs_the_head() -> TestResult {
    let shop = Shop::new("proxiima_decision_series").await?;
    let (made, _) = shop.slots().await?;
    let first = handle_of(&made)?;
    let change = json!({"statement": "Pickup slots are 10 minutes", "supersedes": first,
        "drop": [slot(&made, 1)], "idempotency_key": "ten",
        "rests_on": [{"said": "Ten will do.", "speaker": "person"}]});
    let next = shop.call(DECIDE, change.clone()).await?;
    let second = handle_of(&next)?;
    assert_eq!(next["superseded"], first);
    let why = shop.why(&second).await?;
    assert_eq!(texts(&why), [QUEUE, "Ten will do."]);
    assert_eq!(why["replaced"]["state"], "readable");
    assert_eq!(why["replaced"]["handle"], first);
    assert_eq!(why["replaced"]["statement"], SLOTS);
    assert_eq!(texts(&shop.why(&first).await?), [QUEUE, FIFTEEN]);
    assert_eq!(shop.noted_in(&slot(&made, 0)).await?, first);
    assert_eq!(shop.noted_in(&slot(&next, 1)).await?, second);

    // A lost reply answers what was written.
    let again = shop.call(DECIDE, change.clone()).await?;
    assert_eq!(again["handle"], second);
    assert_eq!(again["idempotent_replay"], true);
    assert_eq!(again["sentences"], next["sentences"]);

    let mut late = change;
    late["idempotency_key"] = json!("eleven");
    late["statement"] = json!("Pickup slots are 11 minutes");
    let refused = shop.call(DECIDE, late).await?;
    assert_eq!(codes(&refused), ["head_moved"]);
    assert_eq!(refused["refusals"][0]["head"], second);

    shop.call("core_forget", json!({"memory": first})).await?;
    let gone = shop.why(&second).await?;
    assert_eq!(gone["replaced"], json!({"state": "gone"}));
    assert_eq!(texts(&gone), [QUEUE, "Ten will do."]);
    shop.env.shutdown().await;
    Ok(())
}

/// Someone reads the stored conversations later and records what they find.
#[tokio::test]
async fn decision_found_later_is_of_the_day_it_was_taken() -> TestResult {
    let shop = Shop::new("proxiima_decision_day").await?;
    let turn = async |speaker: &str, said: Option<&str>, text: &str| -> TestResult<String> {
        let mut turn = json!({"conversation_id": "undated", "speaker": speaker,
                              "text": text, "idempotency_key": text});
        if let Some(said) = said {
            turn["conversation_id"] = json!(CONVERSATION);
            turn["observed_at"] = json!(said);
        }
        let store = "core_record_utterance";
        let member = shop.env.call_as_member(shop.person, &shop.me, store, turn);
        handle_of(&member.await?)
    };
    let asked = turn(
        "agent",
        Some("2026-03-02T23:58:00Z"),
        "Shall we close at five?",
    )
    .await?;
    let said = turn(
        "user",
        Some("2026-03-04T09:03:00Z"),
        "Yes. The till is slow.",
    )
    .await?;
    let undated = turn("user", None, "Six is too late.").await?;
    let times = async |decision: &str| -> TestResult<[Value; 2]> {
        let read = format!("proxiima://memory/{decision}");
        let read = shop.env.read(&read).await?;
        Ok(["occurred_at", "created_at"].map(|time| read[time].clone()))
    };
    let decide = json!({"statement": "The shop closes at five", "idempotency_key": "five",
        "rests_on": [{"turn": asked, "anchor": "close at five"},
                     {"turn": said, "anchor": "Yes", "answers": 0}]});
    let made = shop.call(DECIDE, decide.clone()).await?;
    let first = handle_of(&made)?;
    assert_eq!(times(&first).await?[0], "2026-03-04T00:00:00Z");
    let that_day = shop
        .call(
            "core_search_memories",
            json!({"query": "closes", "mode": "lexical", "schema_id": "core/decision-v1",
                   "time_basis": "observed",
                   "since": "2026-03-04T00:00:00Z", "until": "2026-03-04T23:59:59Z"}),
        )
        .await?;
    assert_eq!(that_day["memories"][0]["memory"], first, "{that_day}");

    // A sentence of an earlier day than the first version's is of its own day,
    // and the version that brings it is the current one all the same.
    let next = shop
        .call(
            DECIDE,
            json!({"statement": "The shop closes at five sharp", "supersedes": first,
                   "rests_on": [{"turn": asked, "anchor": "Shall we close"}]}),
        )
        .await?;
    let second = handle_of(&next)?;
    assert_eq!(times(&second).await?[0], "2026-03-02T00:00:00Z");
    let again = shop.call(DECIDE, decide).await?;
    assert_eq!(again["handle"], first);
    assert_eq!(times(&first).await?[0], "2026-03-04T00:00:00Z");

    // Who drops a sentence, here the answer, does so now. Words of no stored
    // turn, and those of a turn sent without a time, are of now.
    let mut of_now = vec![
        json!({"statement": "The shop closes at five", "supersedes": second,
                                 "drop": [slot(&made, 1)]}),
    ];
    for sentence in [
        json!({"said": "Nine will do.", "speaker": "person"}),
        json!({"turn": undated, "anchor": "Six is too late"}),
    ] {
        of_now.push(json!({"statement": "The hours change",
                           "rests_on": [{"turn": said, "anchor": "till is slow"}, sentence]}));
    }
    for call in of_now {
        let made = handle_of(&shop.call(DECIDE, call).await?)?;
        let [occurred, created] = times(&made).await?;
        assert_eq!(occurred, created);
    }
    shop.env.shutdown().await;
    Ok(())
}

// `Proxiima.Decisions.others_learn_only_a_count`.
#[tokio::test]
async fn decision_deleted_sentence_shows_as_deleted_to_its_sayer_alone() -> TestResult {
    let shop = Shop::new("proxiima_decision_deleted").await?;
    let (made, _) = shop.slots().await?;
    let decision = handle_of(&made)?;
    shop.give_to_group(&decision).await?;
    let before = shop.colleague_why(&decision).await?;
    shop.delete_sentence(&slot(&made, 0)).await?;

    assert_eq!(shop.colleague_why(&decision).await?, before);
    let mine = shop.why(&decision).await?;
    assert_eq!(texts(&mine), [FIFTEEN]);
    assert_eq!(mine["sentences"]["deleted"], 1);
    assert_eq!(mine["sentences"]["not_readable"], 0);
    let [recalled] = shop.recalled((shop.person, &shop.me), [&decision]).await?;
    assert_eq!(
        recalled,
        Some(json!([{"speaker": "person", "text": FIFTEEN}]))
    );

    // The next version still tells its writer, and nobody else.
    let change = json!({"statement": "Pickup slots are 20 minutes", "supersedes": decision});
    let own = handle_of(&shop.call(DECIDE, change.clone()).await?)?;
    assert_eq!(shop.why(&own).await?["sentences"]["deleted"], 1);
    let theirs = handle_of(&shop.colleague_calls(DECIDE, change).await?)?;
    assert_eq!(
        shop.colleague_why(&theirs).await?["sentences"],
        before["sentences"]
    );
    shop.env.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn decision_answer_belongs_to_its_question() -> TestResult {
    let shop = Shop::new("proxiima_decision_answer").await?;
    let question = "Should the library stay open until 17:00?";
    shop.turn("agent", 1, "Shall we paint the door?").await?;
    let older = shop.turn("user", 2, "Yes.").await?;
    let asked = shop.turn("agent", 3, question).await?;
    // A turn knows its speaker; naming them too is no fault.
    let ask = json!({"turn": asked, "anchor": "until 17:00", "speaker": "agent"});

    // No later "Yes." is stored yet, and the older one answers nothing here.
    for yes in [
        json!({"said": "Yes.", "speaker": "person", "conversation_id": CONVERSATION, "answers": 0}),
        json!({"turn": older, "anchor": "Yes", "answers": 0}),
    ] {
        let early = shop
            .call(
                DECIDE,
                json!({"statement": "The library closes at 17:00", "rests_on": [ask, yes]}),
            )
            .await?;
        assert_eq!(early["sentences"][0]["proof"], "proven", "{early}");
        assert_eq!(early["sentences"][1]["proof"], "noted", "{early}");
    }

    shop.turn("user", 4, "Yes.").await?;
    shop.turn("user", 5, "Yes. And the café too.").await?;
    let made = shop
        .call(
            DECIDE,
            json!({"statement": "The library stays open until 17:00", "rests_on": [ask,
                {"said": "Yes.", "speaker": "person", "conversation_id": CONVERSATION,
                 "answers": 0}]}),
        )
        .await?;
    let decision = handle_of(&made)?;
    let items = &shop.why(&decision).await?["sentences"]["items"];
    assert_eq!(items[0]["text"], question);
    assert_eq!(items[0]["speaker"], "agent");
    assert_eq!(items[0].get("answers"), None);
    assert_eq!(items[1]["proof"], "proven", "{items}");
    assert_eq!(items[1]["said_at"], "2026-03-02T09:04:00Z");
    assert_eq!(items[1]["answers"], 0);

    let refused = shop
        .call(
            DECIDE,
            json!({"statement": "The library stays open", "supersedes": decision,
                   "drop": [slot(&made, 0)]}),
        )
        .await?;
    assert_eq!(codes(&refused), ["question_dropped"]);
    shop.env.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn decision_refusals_name_the_item_and_write_nothing() -> TestResult {
    let shop = Shop::new("proxiima_decision_refused").await?;
    let turn = shop.turn("user", 1, "Open at nine. Close at nine.").await?;
    let foreign = handle_of(
        &shop
            .colleague_calls(
                "core_record_utterance",
                json!({"conversation_id": CONVERSATION, "speaker": "user", "text": FIFTEEN,
                       "idempotency_key": "theirs"}),
            )
            .await?,
    )?;
    let refused = shop
        .call(
            DECIDE,
            json!({"statement": SLOTS, "rests_on": [
                {"turn": turn, "anchor": "at nine"},
                {"said": FIFTEEN, "speaker": "person", "conversation_id": CONVERSATION},
                {"turn": turn, "anchor": "at ten"},
                {"turn": foreign, "anchor": "15"},
                {"turn": Uuid::now_v7(), "anchor": "15"},
                {"said": "x".repeat(1001), "speaker": "person"},
                {"turn": turn, "anchor": "Open", "speaker": "agent"},
            ]}),
        )
        .await?;
    assert_eq!(
        codes(&refused),
        [
            "quote_ambiguous",
            "quote_not_found",
            "turn_not_usable",
            "turn_not_usable",
            "sentence_too_long",
            "quote_not_found"
        ]
    );
    let items = refused["refusals"].as_array().unwrap().iter();
    assert_eq!(
        items.map(|refusal| &refusal["item"]).collect::<Vec<_>>(),
        [0, 2, 3, 4, 5, 6]
    );
    assert_eq!(
        shop.count("SELECT count(*) FROM proxiima_core.decision_v1")
            .await?,
        0
    );

    let eight: Vec<_> = (0..8)
        .map(|at| json!({"said": format!("Reason {at}."), "speaker": "person"}))
        .collect();
    let full = shop
        .call(DECIDE, json!({"statement": SLOTS, "rests_on": eight}))
        .await?;
    for (at, sentence) in eight.iter().enumerate() {
        assert_eq!(full["sentences"][at]["text"], sentence["said"], "{full}");
    }
    let over = shop
        .call(
            DECIDE,
            json!({"statement": "One more", "supersedes": full["handle"], "rests_on": [eight[0]]}),
        )
        .await?;
    assert_eq!(codes(&over), ["too_many_sentences"]);

    // The proof is never the caller's to give.
    for wrong in [
        json!({"said": FIFTEEN, "speaker": "person", "proof": "typed"}),
        json!({"said": FIFTEEN}),
        json!({"said": FIFTEEN, "speaker": "person", "answers": 0}),
    ] {
        let error = shop
            .env
            .call_as_member(
                shop.person,
                &shop.me,
                DECIDE,
                json!({"statement": SLOTS, "rests_on": [wrong]}),
            )
            .await
            .expect_err("an item outside the contract");
        assert_eq!(error.kind(), CoreMcpErrorKind::InvalidInput, "{error}");
    }
    shop.env.shutdown().await;
    Ok(())
}

/// `Proxiima.Decisions.only_a_stored_unit_is_proven` and
/// `Proxiima.Decisions.an_unattested_session_is_not_called_apart`.
#[tokio::test]
async fn decision_session_proves_nothing_with_its_own_turns() -> TestResult {
    let shop = Shop::new("proxiima_decision_session").await?;
    let (agent, capture) = (shop.session(10), shop.session(11));
    let own = shop.turn_as(&agent, "user", 1, FIFTEEN).await?;
    let captured = shop.turn_as(&capture, "user", 2, QUEUE).await?;
    let made = shop
        .env
        .call_as_member(
            shop.person,
            &agent,
            DECIDE,
            json!({"statement": SLOTS, "rests_on": [
                {"turn": own, "anchor": "15"}, {"turn": captured, "anchor": "forty"}]}),
        )
        .await?;
    let why = shop.why(&handle_of(&made)?).await?;
    let items = why["sentences"]["items"].as_array().unwrap();
    let of = |text: &str| items.iter().find(|item| item["text"] == text).unwrap();
    assert_eq!(of(FIFTEEN)["proof"], "noted", "{why}");
    assert_eq!(of(FIFTEEN).get("recorded_apart"), None);
    assert_eq!(of(QUEUE)["proof"], "proven");
    assert_eq!(of(QUEUE)["recorded_apart"], true);
    shop.env.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn decision_row_keeps_no_read() -> TestResult {
    let shop = Shop::new("proxiima_decision_reads").await?;
    let mut reads = Vec::new();
    for title in ["one", "two", "three"] {
        let memory = shop.env.remember(title).await?;
        reads.push(proxiima::host::ReadPin::Local {
            memory: proxiima_core::MemoryId::new(Uuid::parse_str(&memory)?),
            space: shop.person,
        });
    }
    let authz = shop
        .me
        .clone()
        .with_read_set(proxiima::host::ReadSet::new(reads)?)?;
    let args = json!({"title": "note", "body": "note", "tags": []});
    let call = |tool, args| shop.env.call_as_member(shop.person, &authz, tool, args);
    let note = handle_of(&call("core_remember", args).await?)?;
    let decision = handle_of(&call(DECIDE, json!({"statement": SLOTS})).await?)?;
    let admin = shop.env.admin().await?;
    for (memory, kept) in [(note, 3), (decision, 0)] {
        let count: i32 =
            sqlx::query_scalar("SELECT cardinality(reads) FROM proxiima_core.memory WHERE t = $1")
                .bind(Uuid::parse_str(&memory)?)
                .fetch_one(&admin)
                .await?;
        assert_eq!(count, kept, "{memory}");
    }
    admin.close().await;
    shop.env.shutdown().await;
    Ok(())
}

/// The audience of a Goal reads the decision, the number of its sentences and
/// nothing else, and finds it by none of their words.
#[tokio::test]
async fn decision_seen_through_a_goal_shows_only_a_count() -> TestResult {
    let shop = Shop::new("proxiima_decision_goal").await?;
    let (made, _) = shop.slots().await?;
    let decision = handle_of(&made)?;
    let note = shop.env.remember(QUEUE).await?;
    let guest = shop.publish(&[&decision, &note]).await?;
    let uri = format!("proxiima://memory/{decision}/why");
    let why = shop.env.read_as(guest, &uri).await?;
    assert_eq!(why["decision"]["statement"], SLOTS);
    assert_eq!(why["decision"]["visible_to"]["kind"], "goal");
    assert_eq!(
        why["sentences"],
        json!({"state": "recorded", "not_readable": 2, "items": []})
    );
    assert_eq!(why["replaced"], json!({"state": "not_readable"}));
    // The guest finds the published note by the words, and not the decision.
    let authz = super::space_authz(guest, vec![guest], Role::viewer());
    assert!(shop.found_by_words(&shop.me).await?.contains(&decision));
    assert_eq!(shop.found_by_words(&authz).await?, [note]);
    assert_eq!(shop.recalled((guest, &authz), [&decision]).await?, [None]);

    // Under the row policies alone the guest reads the statement and the slots,
    // which open no row.
    let rows = shop.rows_under_policies(&authz).await?;
    assert!(rows.contains(SLOTS), "{rows}");
    for hidden in ["forty", "forti", "Make it"] {
        assert!(!rows.contains(hidden), "{hidden} in {rows}");
    }
    assert!(!why.to_string().contains(&slot(&made, 0)), "{why}");
    shop.delete_sentence(&slot(&made, 0)).await?;
    assert_eq!(shop.env.read_as(guest, &uri).await?, why);

    let mine = shop.why(&decision).await?;
    let came_of = mine["came_of"]["items"].as_array().unwrap();
    assert!(
        came_of
            .iter()
            .any(|item| item["kind"] == "Goal" && item["title"] == "No queue on the 24th"),
        "{mine}"
    );
    shop.env.shutdown().await;
    Ok(())
}

/// `Causa.Decisions.no_sentence_is_lost_in_silence`: who sees a decision only
/// through a Goal corrects it with all its sentences, reads as many as before
/// and no more when the Goal is gone.
#[tokio::test]
async fn decision_corrected_through_a_goal_loses_no_sentence() -> TestResult {
    let shop = Shop::new("proxiima_decision_goal_correction").await?;
    let (made, _) = shop.slots().await?;
    let decision = handle_of(&made)?;
    let guest = shop.publish(&[&decision]).await?;
    let correct = |supersedes: &str, rests_on: Value| {
        json!({"statement": "Pickup slots are 20 minutes", "supersedes": supersedes,
               "rests_on": rests_on})
    };
    let mine = json!([{"said": "Fifteen is too tight.", "speaker": "person"}]);
    let corrected = shop
        .env
        .call_as(guest, DECIDE, correct(&decision, mine))
        .await?;
    let correction = handle_of(&corrected)?;
    let uri = format!("proxiima://memory/{correction}/why");
    let why = shop.env.read_as(guest, &uri).await?;
    assert_eq!(
        why["decision"]["visible_to"]["owner"],
        json!(guest.into_inner())
    );
    assert_eq!(why["sentences"]["not_readable"], 2, "{why}");
    assert_eq!(texts(&why), ["Fifteen is too tight."]);
    let hidden = [QUEUE, FIFTEEN, &slot(&made, 0), &slot(&made, 1)];
    for hidden in hidden {
        assert!(!corrected.to_string().contains(hidden), "{corrected}");
        assert!(!why.to_string().contains(hidden), "{why}");
    }

    // The next version of the correction keeps them too, and a sentence the
    // guest cannot name is not dropped.
    let again = shop
        .env
        .call_as(guest, DECIDE, correct(&correction, json!([])))
        .await?;
    let uri = format!("proxiima://memory/{}/why", handle_of(&again)?);
    let before = shop.env.read_as(guest, &uri).await?;
    assert_eq!(before["sentences"], why["sentences"]);

    shop.count("WITH gone AS (DELETE FROM proxiima_core.goal_memory_publication RETURNING 1) SELECT count(*) FROM gone")
        .await?;
    assert!(
        shop.env
            .read_as(guest, &format!("proxiima://memory/{decision}/why"))
            .await
            .is_err()
    );
    let after = shop.env.read_as(guest, &uri).await?;
    assert_eq!(after["sentences"], before["sentences"]);
    shop.env.shutdown().await;
    Ok(())
}

/// A viewer of a group writes nothing there and still corrects its decision
/// privately.
#[tokio::test]
async fn decision_corrected_by_a_viewer_stays_private() -> TestResult {
    let shop = Shop::new("proxiima_decision_viewer").await?;
    let (made, _) = shop.slots().await?;
    let decision = handle_of(&made)?;
    shop.give_to_group(&decision).await?;
    let viewer = someone();
    let authz = shop
        .env
        .stored_in(viewer, shop.group, Role::viewer())
        .await?;
    let read = async |memory: &str| {
        let uri = format!("proxiima://memory/{memory}/why");
        shop.env.read_as_member(viewer, &authz, &uri).await
    };
    let group = async || -> TestResult<_> {
        Ok((
            shop.colleague_why(&decision).await?,
            shop.rows(shop.group).await?,
        ))
    };
    let before = group().await?;
    // From a session of their own and from one that works in the group.
    for session in [viewer, shop.group] {
        let decided = json!({"statement": "Pickup slots are 20 minutes", "supersedes": decision,
                             "rests_on": [{"said": "Too tight.", "speaker": "person"}]});
        let corrected = shop
            .env
            .call_as_member(session, &authz, DECIDE, decided)
            .await?;
        assert_eq!(corrected["corrects"], decision, "{corrected}");
        let why = read(&handle_of(&corrected)?).await?;
        assert_eq!(
            why["decision"]["visible_to"],
            json!({"kind": "person", "owner": viewer.into_inner()})
        );
        assert_eq!(why["sentences"]["not_readable"], 2, "{why}");
        assert_eq!(texts(&why), ["Too tight."]);
        assert!(shop.colleague_why(&handle_of(&corrected)?).await.is_err());
        let export = shop.export(shop.group).await?;
        assert!(!export.contains(&handle_of(&corrected)?), "{export}");
    }
    assert_eq!(group().await?, before, "the group reads nothing new");
    shop.env.shutdown().await;
    Ok(())
}

/// A recall of several decisions orders each by its own sentences. The first
/// lost the place of its first sentence with the person who said it, and the
/// second holds a later sentence of the same number.
#[tokio::test]
async fn decisions_recalled_together_keep_their_own_order() -> TestResult {
    const LATER: &str = "The bell is too loud.";
    let shop = Shop::new("proxiima_decision_together").await?;
    let group = shop.group.into_inner();
    let share = |made: &Value| -> TestResult<Value> {
        let (decision, give) = (handle_of(made)?, [slot(made, 0)]);
        Ok(json!({"action": "share", "decision": decision, "give": give, "to": group}))
    };
    // The version the group holds: a new one where a correction joined its own.
    let holds = |made: &Value, shared: &Value| handle_of(shared).or_else(|_| handle_of(made));
    let person = |words: &str| json!([{"said": words, "speaker": "person"}]);
    let first = json!({"statement": SLOTS, "rests_on": person(QUEUE)});
    let first = shop.call(DECIDE, first).await?;
    let shared = shop.call("core_share", share(&first)?).await?;
    let first = holds(&first, &shared)?;
    let more = json!({"statement": SLOTS, "supersedes": first, "rests_on": person(FIFTEEN)});
    let bell = json!({"statement": "The bell goes", "rests_on": person(LATER)});
    let mut held = Vec::new();
    for decision in [more, bell] {
        let made = shop.colleague_calls(DECIDE, decision).await?;
        let shared = shop.colleague_calls("core_share", share(&made)?).await?;
        held.push(holds(&made, &shared)?);
    }
    let (system, person) = (shop.env.system(), shop.person.as_user());
    let erase = shop
        .env
        .engine()
        .erase_personal_owner(&system, person, "together".into());
    erase.await?;

    let colleague = (shop.colleague, &shop.theirs);
    let recalled = shop.recalled(colleague, [&held[0], &held[1]]).await?;
    let said = |text: &str| json!({"speaker": "person", "text": text});
    assert_eq!(
        recalled,
        [
            Some(json!([said(QUEUE), said(FIFTEEN)])),
            Some(json!([said(LATER)]))
        ]
    );
    let alone = shop.colleague_why(&held[0]).await?;
    assert_eq!(texts(&alone), [QUEUE, FIFTEEN]);
    shop.env.shutdown().await;
    Ok(())
}

/// `Proxiima.ErasureExport.a_content_erase_keeps_the_person_and_leaves_no_content`:
/// a person's erase takes the sentences they said, also those of a decision a
/// group holds, and the decision stays with the group.
#[tokio::test]
async fn decision_originals_go_with_their_person() -> TestResult {
    let shop = Shop::new("proxiima_decision_erase").await?;
    let (made, _) = shop.slots().await?;
    let decision = handle_of(&made)?;
    shop.give_to_group(&decision).await?;
    shop.call(
        DECIDE,
        json!({"statement": "Mine", "rests_on": [{"said": "Mine.", "speaker": "person"}]}),
    )
    .await?;
    assert_eq!(shop.count(ORIGINALS).await?, 3);

    let outcome = shop
        .env
        .engine()
        .erase_personal_owner(
            &shop.env.system(),
            shop.person.as_user(),
            "decision-drop".into(),
        )
        .await?;
    let proxiima::OwnerEraseOutcome::Completed { counts, .. } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(counts.get("decision_sentence_originals"), 3, "{counts:?}");
    assert_eq!(shop.count(ORIGINALS).await?, 0);
    let theirs = shop.colleague_why(&decision).await?;
    assert_eq!(theirs["decision"]["statement"], SLOTS);
    assert_eq!(theirs["sentences"]["not_readable"], 2);
    shop.env.shutdown().await;
    Ok(())
}

// `Proxiima.Decisions.a_move_out_of_a_personal_space_gives_nothing`.
#[tokio::test]
async fn decision_correction_moved_to_a_group_names_no_other_version() -> TestResult {
    let shop = Shop::new("proxiima_decision_moved_correction").await?;
    let (made, _) = shop.slots().await?;
    let decision = handle_of(&made)?;
    let next = json!({"statement": "Pickup slots are 20 minutes", "supersedes": decision});
    let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
    let there = shop
        .env
        .stored_in(shop.person, group, Role::admin())
        .await?;
    shop.give_to_group(&decision).await?;
    let correction = handle_of(&shop.call(DECIDE, next).await?)?;
    let give = json!({"action": "transfer_to_owner", "entity": correction,
                      "to_owner": group.into_inner()});
    shop.env
        .call_as_member(shop.person, &there, "core_transfer", give)
        .await?;
    let rows = shop.rows(group).await?;
    assert!(rows.contains(&correction), "{rows}");
    assert!(!rows.contains(&decision), "{rows}");
    shop.env.shutdown().await;
    Ok(())
}

/// A long message is stored in pieces, and a sentence at the edge of a piece
/// may be the rest of another one.
// `Proxiima.Decisions.only_a_stored_unit_is_proven`.
#[tokio::test]
async fn decision_sentence_at_the_edge_of_a_piece_is_noted() -> TestResult {
    let shop = Shop::new("proxiima_decision_pieces").await?;
    let store = async |conversation: &str, key: &str, text: &str| {
        let turn = json!({"conversation_id": conversation, "speaker": "user", "text": text,
                          "observed_at": "2026-03-02T09:00:00Z",
                          "idempotency_key": format!("{conversation}-{key}")});
        handle_of(&shop.call("core_record_utterance", turn).await?)
    };
    let said = |conversation: &str, words: &str| json!({"said": words, "speaker": "person", "conversation_id": conversation});

    // Both pieces are stored. Only a sentence inside one of them is proven.
    let first = store("codex/both", "1", "It is late. Whatever you do, don't").await?;
    let last = store("codex/both", "2", "make it fifteen. We open at ten. Thanks").await?;
    let inside = said("codex/both", "We open at ten.");
    assert_eq!(shop.proof_of(inside).await?, "proven");
    for edge in [
        "make it fifteen.",
        "Whatever you do, don't make it fifteen.",
    ] {
        assert_eq!(
            shop.proof_of(said("codex/both", edge)).await?,
            "noted",
            "{edge}"
        );
    }
    let quoted = json!({"turn": last, "anchor": "make it"});
    assert_eq!(shop.proof_of(quoted.clone()).await?, "noted");

    // Forgetting the first piece makes nothing of the second a sentence.
    shop.call("core_forget", json!({"memory": first})).await?;
    assert_eq!(shop.proof_of(quoted).await?, "noted");
    let edge = said("codex/both", "make it fifteen.");
    assert_eq!(shop.proof_of(edge).await?, "noted");

    // Neither does giving the first piece to the group.
    let first = store("codex/moved", "1", "It is late. Whatever you do, don't").await?;
    let last = store(
        "codex/moved",
        "2",
        "make it fifteen. We open at ten. Thanks",
    )
    .await?;
    shop.give_to_group(&first).await?;
    for quoted in [
        said("codex/moved", "make it fifteen."),
        json!({"turn": last, "anchor": "make it"}),
    ] {
        assert_eq!(shop.proof_of(quoted.clone()).await?, "noted", "{quoted}");
    }
    let inside = said("codex/moved", "We open at ten.");
    assert_eq!(shop.proof_of(inside).await?, "proven");
    // The group's turn itself proves nothing.
    let refused = shop
        .call(
            DECIDE,
            json!({"statement": "Close late",
                   "rests_on": [{"turn": first, "anchor": "It is late"}]}),
        )
        .await?;
    assert_eq!(codes(&refused), ["turn_not_usable"]);
    let moved = said("codex/moved", "It is late.");
    assert_eq!(shop.proof_of(moved).await?, "noted");

    // A middle piece that was never stored, and pieces stored back to front.
    store("codex/gap", "1", "It is late. We will not").await?;
    let last = store("codex/gap", "3", " close at nine.").await?;
    let quoted = json!({"turn": last, "anchor": "nine"});
    assert_eq!(shop.proof_of(quoted).await?, "noted");
    store("codex/back", "2", "make it fifteen.").await?;
    store("codex/back", "1", "Whatever you do, don't").await?;
    let edge = said("codex/back", "make it fifteen.");
    assert_eq!(shop.proof_of(edge).await?, "noted");

    // The first piece lies outside the turns a sentence is looked for in.
    store("codex/long", "1", "Whatever you do, don't").await?;
    store("codex/long", "2", "make it fifteen.").await?;
    let later: Vec<_> = (0..499)
        .map(|at| {
            json!({"conversation_id": "codex/long", "text": format!("Line {at}."),
                   "speaker": if at % 2 == 0 { "agent" } else { "user" },
                   "observed_at": format!("2026-03-02T10:{:02}:{:02}Z", at / 60, at % 60),
                   "idempotency_key": format!("codex/long-{}", at + 3)})
        })
        .collect();
    for turns in later.chunks(20) {
        shop.call("core_record_utterance_batch", json!({"turns": turns}))
            .await?;
    }
    let edge = said("codex/long", "make it fifteen.");
    assert_eq!(shop.proof_of(edge).await?, "noted");
    shop.env.shutdown().await;
    Ok(())
}

/// Sentences stand as their turns do, also where turns share a time, and an
/// answer behind its question.
#[tokio::test]
async fn decision_sentences_stand_in_the_order_of_their_turns() -> TestResult {
    const NINE: &str = "2026-03-02T09:01:00Z";
    let shop = Shop::new("proxiima_decision_order").await?;
    // Two pieces of one message.
    let thirty = "First, the slots stay at thirty.";
    let forget = "No, forget that, make them fifteen.";
    let first = format!(
        "{}{thirty} So much for that.",
        "It is a long story. ".repeat(375)
    );
    let second = format!("And so on. {forget} Thanks.");
    let order = shop
        .order_of(
            "codex/pieces",
            &[("user", NINE, &first), ("user", NINE, &second)],
            &[(1, "forget that", None), (0, "stay at thirty", None)],
        )
        .await?;
    assert_eq!(order, [thirty, forget]);

    // A question and its answer of one time, each beside another sentence.
    let order = shop
        .order_of(
            "codex/till",
            &[
                (
                    "agent",
                    NINE,
                    "It is slow. Close early? The till is free after five.",
                ),
                ("user", NINE, "Yes. Make it five."),
            ],
            &[
                (0, "Close early", None),
                (1, "Yes", Some(0)),
                (1, "five", None),
                (0, "till is free", None),
            ],
        )
        .await?;
    assert_eq!(
        order,
        [
            "Close early?",
            "The till is free after five.",
            "Yes.",
            "Make it five."
        ]
    );

    // Turns of one millisecond, and the later one was stored first.
    let order = shop
        .order_of(
            "codex/micros",
            &[
                ("user", "2026-03-02T09:01:00.000002Z", "Fifteen it is."),
                (
                    "user",
                    "2026-03-02T09:01:00.000001Z",
                    "It was cold. Then we counted.",
                ),
            ],
            &[(0, "Fifteen", None), (1, "counted", None)],
        )
        .await?;
    assert_eq!(order, ["Then we counted.", "Fifteen it is."]);

    // The answer was stored before its question, both at one time.
    let order = shop
        .order_of(
            "codex/early-answer",
            &[
                ("user", NINE, "Well. Yes. Until five. Good."),
                (
                    "user",
                    NINE,
                    "So. Do we close early? Then we save an hour. Good.",
                ),
            ],
            &[
                (1, "close early", None),
                (1, "save an hour", None),
                (0, "Until five", Some(0)),
                (0, "Yes", Some(0)),
            ],
        )
        .await?;
    assert_eq!(
        order,
        [
            "Do we close early?",
            "Yes.",
            "Until five.",
            "Then we save an hour."
        ]
    );
    // The rows that follow the decisions count to the same order.
    let other = "SELECT count(*) FROM (
           SELECT s.\"position\" AS number, row_number() OVER (PARTITION BY s.t ORDER BY o.place)
                  AS place
             FROM proxiima_core.decision_sentence s
             JOIN proxiima_core.decision_sentence_original o USING (t, slot)) AS numbered
          WHERE number IS DISTINCT FROM place";
    assert_eq!(shop.count(other).await?, 0);
    shop.env.shutdown().await;
    Ok(())
}

// `Proxiima.Decisions.an_unknown_time_leaves_a_doubt`,
// `Proxiima.Decisions.SameTime`.
#[tokio::test]
async fn decision_pieces_match_ledger_vectors() -> TestResult {
    let shop = Shop::new("proxiima_decision_rest").await?;
    let vectors: Value =
        serde_json::from_str(include_str!("../../../../core/tests/ledger_vectors.json"))?;
    let rows = vectors["Proxiima.Decisions.mayHoldTheRest"]
        .as_array()
        .ok_or("vectors")?;
    assert_eq!(rows.len(), 8);
    for (at, row) in rows.iter().enumerate() {
        let conversation = format!("codex/{at}");
        let other = &row["in"][1];
        let second = match other["sameTime"][0]
            .as_str()
            .or(other.as_str())
            .ok_or("turn")?
        {
            "supplied" => Some("2026-03-02T09:00:00Z"),
            // `decision_arrival_of_a_batch_without_times_proves_its_turns`.
            "storing" => continue,
            "nextToItUntimed" => None,
            "apart" => Some("2026-03-02T09:01:00Z"),
            other => panic!("unknown turn {other}"),
        };
        let same = row["in"][0].as_bool().ok_or("same speaker")?;
        for (speaker, observed_at, text) in [
            (
                if same { "user" } else { "agent" },
                Some("2026-03-02T09:00:00Z"),
                "Whatever you do, don't",
            ),
            ("user", second, "make it 15."),
        ] {
            let mut turn = json!({"conversation_id": conversation, "speaker": speaker,
                "text": text, "idempotency_key": format!("{at}-{text}")});
            if let Some(observed_at) = observed_at {
                turn["observed_at"] = json!(observed_at);
            }
            shop.call("core_record_utterance", turn).await?;
        }
        let quoted = json!({"said": "make it 15.", "speaker": "person",
                            "conversation_id": conversation});
        let proof = shop.proof_of(quoted).await?;
        assert_eq!(row["out"], proof == "noted", "{row}: {proof}");
    }
    shop.env.shutdown().await;
    Ok(())
}

/// The person's answer belongs to the agent's last question before it.
#[tokio::test]
async fn decision_answer_after_another_agent_turn_is_noted() -> TestResult {
    let shop = Shop::new("proxiima_decision_two_questions").await?;
    let first = shop
        .turn("agent", 1, "Shall I delete the old price list?")
        .await?;
    let second = shop.turn("agent", 2, "Shall we paint the door?").await?;
    shop.turn("user", 3, "Yes.").await?;
    for (asked, anchor, proof) in [(&first, "price", "noted"), (&second, "door", "proven")] {
        let made = shop
            .call(
                DECIDE,
                json!({"statement": "Do it", "rests_on": [
                    {"turn": asked, "anchor": anchor},
                    {"said": "Yes.", "speaker": "person", "answers": 0,
                     "conversation_id": CONVERSATION}]}),
            )
            .await?;
        let yes = &made["sentences"].as_array().unwrap()[1];
        assert_eq!(yes["proof"], proof, "{anchor}: {made}");
    }
    // An agent's turn at the time of the answer may stand before it, although
    // it was stored after it.
    let asked = shop.turn("agent", 5, "Shall we close early?").await?;
    shop.turn("user", 6, "Yes, please.").await?;
    let please = async || {
        shop.call(
            DECIDE,
            json!({"statement": "Close early", "rests_on": [
                {"turn": asked, "anchor": "early"},
                {"said": "Yes, please.", "speaker": "person", "answers": 0,
                 "conversation_id": CONVERSATION}]}),
        )
        .await
    };
    let made = please().await?;
    assert_eq!(made["sentences"][1]["proof"], "proven", "{made}");
    shop.turn("agent", 6, "Shall we stay closed tomorrow?")
        .await?;
    let made = please().await?;
    assert_eq!(made["sentences"][1]["proof"], "noted", "{made}");

    // The turn between them still counts when it is forgotten, and when it
    // was given to the group.
    let answered_first = async || {
        shop.call(
            DECIDE,
            json!({"statement": "Do it", "rests_on": [
                {"turn": first, "anchor": "price"},
                {"said": "Yes.", "speaker": "person", "answers": 0,
                 "conversation_id": CONVERSATION}]}),
        )
        .await
    };
    shop.call("core_forget", json!({"memory": second})).await?;
    let made = answered_first().await?;
    assert_eq!(made["sentences"][1]["proof"], "noted", "{made}");
    shop.call("core_restore", json!({"memory": second})).await?;
    shop.give_to_group(&second).await?;
    let made = answered_first().await?;
    assert_eq!(made["sentences"][1]["proof"], "noted", "{made}");
    shop.env.shutdown().await;
    Ok(())
}

/// A question that is not proven itself proves no answer, although a stored
/// "Yes." comes next.
#[tokio::test]
async fn decision_answer_to_a_noted_question_is_noted() -> TestResult {
    const PIECES: &str = "codex/noted-question";
    let shop = Shop::new("proxiima_decision_noted_question").await?;
    let mut turns = Vec::new();
    // Without a time, the second turn may go on from the first.
    for (speaker, text) in [
        ("agent", "The evening is slow."),
        (
            "agent",
            "It rains. Shall we close early? Shall I tell the others?",
        ),
        ("user", "Yes."),
    ] {
        let stored = shop
            .call(
                "core_record_utterance",
                json!({"conversation_id": PIECES, "speaker": speaker, "text": text,
                       "idempotency_key": text}),
            )
            .await?;
        turns.push(handle_of(&stored)?);
    }
    for (anchor, proof) in [("early", "proven"), ("others", "noted")] {
        for answer in [
            json!({"said": "Yes.", "speaker": "person", "conversation_id": PIECES, "answers": 0}),
            json!({"turn": turns[2], "anchor": "Yes", "answers": 0}),
        ] {
            let made = shop
                .call(
                    DECIDE,
                    json!({"statement": "Close early", "rests_on": [
                        {"turn": turns[1], "anchor": anchor}, answer]}),
                )
                .await?;
            for sentence in made["sentences"].as_array().ok_or("sentences")? {
                assert_eq!(sentence["proof"], proof, "{anchor}: {made}");
            }
        }
    }
    shop.env.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn decision_replay_answers_the_same_call_alone() -> TestResult {
    let shop = Shop::new("proxiima_decision_replay").await?;
    let (made, _) = shop.slots().await?;
    let first = handle_of(&made)?;
    let ten = json!({"statement": "Pickup slots are 10 minutes", "supersedes": first,
        "idempotency_key": "ten", "rests_on": [{"said": "Ten will do.", "speaker": "person"}]});
    let mut changed = ten.clone();
    changed["rests_on"][0]["said"] = json!("The oven needs ten.");
    let second = handle_of(&shop.call(DECIDE, ten.clone()).await?)?;

    // In the caller's own space the key alone decides.
    let refused = shop.call(DECIDE, changed.clone()).await.unwrap_err();
    assert!(
        refused.to_string().contains("IdempotencyConflict"),
        "{refused}"
    );
    let mut other_key = ten.clone();
    other_key["idempotency_key"] = json!("another");
    let refused = shop.call(DECIDE, other_key).await?;
    assert_eq!(codes(&refused), ["head_moved"]);

    // A move to a group drops the key, so the content decides.
    shop.give_to_group(&second).await?;
    let again = shop.call(DECIDE, ten).await?;
    assert_eq!(again["handle"], second, "{again}");
    assert_eq!(again["idempotent_replay"], true);
    let refused = shop.call(DECIDE, changed).await?;
    assert_eq!(codes(&refused), ["head_moved"]);
    assert_eq!(refused["refusals"][0]["head"], second);
    shop.env.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn decision_originals_count_before_an_erase() -> TestResult {
    let shop = Shop::new("proxiima_decision_counts").await?;
    let (made, turn) = shop.slots().await?;
    shop.give_to_group(&handle_of(&made)?).await?;
    shop.call("core_forget", json!({"memory": turn})).await?;
    let counts = shop
        .env
        .engine()
        .person_content_counts(&shop.env.system(), shop.person.as_user())
        .await?;
    let proxiima::host::PersonContentOutcome::Counts { counts, .. } = counts else {
        panic!("{counts:?}");
    };
    assert_eq!(counts.sentences, 2, "{counts:?}");
    shop.env.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn decision_import_brings_back_the_originals_of_its_person() -> TestResult {
    let shop = Shop::new("proxiima_decision_export").await?;
    let (made, _) = shop.slots().await?;
    let decision = handle_of(&made)?;
    let given = json!({"statement": "Mine", "rests_on": [{"said": "Mine.", "speaker": "person"}]});
    shop.give_to_group(&handle_of(&shop.call(DECIDE, given).await?)?)
        .await?;
    let stream = shop.export(shop.person).await?;

    let other = Env::in_owner("proxiima_decision_import", shop.person, shop.person).await?;
    other
        .engine()
        .import_owner(&other.system(), &mut stream.as_bytes())
        .await
        .map_err(|error| format!("{error:?}"))?;
    let me = other
        .stored_in(shop.person, shop.group, Role::admin())
        .await?;
    let give = json!({"action": "transfer_to_owner", "entity": decision,
                      "to_owner": shop.group.into_inner()});
    other
        .call_as_member(shop.person, &me, "core_transfer", give)
        .await?;
    let uri = format!("proxiima://memory/{decision}/why");
    let why = other.read_as_member(shop.person, &me, &uri).await?;
    assert_eq!(texts(&why), [QUEUE, FIFTEEN], "{why}");
    other.shutdown().await;
    shop.env.shutdown().await;
    Ok(())
}

/// The turns of a colleague who names the same conversation change no proof,
/// neither way, and so tell nobody that they are there.
#[tokio::test]
async fn decision_turns_of_a_colleague_change_no_proof() -> TestResult {
    const PIECES: &str = "codex/pieces";
    const UNTIMED: &str = "codex/untimed";
    let shop = Shop::new("proxiima_decision_colleague").await?;
    let turn = |conversation: &str, speaker: &str, at: Option<&str>, text: &str| {
        let mut turn = json!({"conversation_id": conversation, "speaker": speaker, "text": text,
                              "idempotency_key": format!("{conversation} {text}")});
        if let Some(at) = at {
            turn["observed_at"] = json!(format!("2026-03-02T09:{at}:00Z"));
        }
        turn
    };
    let theirs = async |mut turn: Value| {
        turn["space"] = json!(shop.group.into_inner());
        handle_of(&shop.colleague_calls("core_record_utterance", turn).await?)
    };
    let mine = async |turn: Value| shop.call("core_record_utterance", turn).await;
    let question = shop.turn("agent", 1, "Shall we paint the door?").await?;
    shop.turn("user", 3, "Yes.").await?;
    mine(turn(PIECES, "user", Some("05"), "Make it fifteen.")).await?;
    mine(turn(UNTIMED, "user", None, "Whatever you do, don't")).await?;
    let between = [
        turn(CONVERSATION, "agent", Some("02"), "Shall we close early?"),
        turn(PIECES, "user", Some("05"), "Whatever you do, don't"),
        turn(UNTIMED, "agent", None, "One moment."),
    ];
    let mut seen = Vec::new();
    for turn in between {
        seen.push(theirs(turn).await?);
    }
    mine(turn(UNTIMED, "user", None, "make it fifteen.")).await?;

    for case in ["live", "forgotten"] {
        let made = shop
            .call(
                DECIDE,
                json!({"statement": "Paint the door", "rests_on": [
                    {"turn": question, "anchor": "door"},
                    {"said": "Yes.", "speaker": "person", "answers": 0,
                     "conversation_id": CONVERSATION}]}),
            )
            .await?;
        let whole = json!({"said": "Make it fifteen.", "speaker": "person",
                           "conversation_id": PIECES});
        let piece = json!({"said": "make it fifteen.", "speaker": "person",
                           "conversation_id": UNTIMED});
        assert_eq!(
            json!([
                made["sentences"][1]["proof"],
                shop.proof_of(whole).await?,
                shop.proof_of(piece).await?
            ]),
            json!(["proven", "proven", "noted"]),
            "{case}"
        );
        if case == "live" {
            for turn in &seen {
                shop.colleague_calls("core_forget", json!({"memory": turn}))
                    .await?;
            }
        }
    }
    shop.env.shutdown().await;
    Ok(())
}

/// A forgotten decision keeps its rows for a restore and for the export, and
/// the person's erase takes them all the same.
#[tokio::test]
async fn decision_forgotten_keeps_its_rows_until_the_erase() -> TestResult {
    const TABLES: [&str; 4] = [
        "proxiima_core.decision_statement",
        "proxiima_core.decision_v1",
        "proxiima_core.decision_sentence",
        "proxiima_core.decision_sentence_original",
    ];
    let shop = Shop::new("proxiima_decision_forgotten").await?;
    let (made, _) = shop.slots().await?;
    let decision = handle_of(&made)?;
    let said = shop.why(&decision).await?;
    let exported = async || -> TestResult<Vec<String>> {
        let export = shop.export(shop.person).await?;
        let names = |line: &&str| {
            TABLES
                .iter()
                .any(|table| line.contains(&format!("\"{table}\"")))
        };
        Ok(export.lines().filter(names).map(str::to_owned).collect())
    };
    let before = exported().await?;
    for table in TABLES {
        let line = before.iter().find(|line| line.contains(table));
        assert!(line.is_some(), "{table} in {before:?}");
    }

    shop.call("core_forget", json!({"memory": decision}))
        .await?;
    assert!(shop.why(&decision).await.is_err(), "a forgotten decision");
    let rows = |lines: &[String]| {
        lines
            .iter()
            .filter(|line| line.contains(&decision))
            .filter(|line| !line.contains("sidecar_tables"))
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(rows(&exported().await?), rows(&before));
    shop.call("core_restore", json!({"memory": decision}))
        .await?;
    assert_eq!(shop.why(&decision).await?, said);

    shop.call("core_forget", json!({"memory": decision}))
        .await?;
    shop.env
        .engine()
        .erase_personal_owner(
            &shop.env.system(),
            shop.person.as_user(),
            "decision-drop".into(),
        )
        .await?;
    let left = shop
        .count(
            "SELECT (SELECT count(*) FROM proxiima_core.decision_statement)
                  + (SELECT count(*) FROM proxiima_core.decision_v1)
                  + (SELECT count(*) FROM proxiima_core.decision_sentence)
                  + (SELECT count(*) FROM proxiima_core.decision_sentence_original)",
        )
        .await?;
    assert_eq!(left, 0);
    shop.env.shutdown().await;
    Ok(())
}

/// A decision replaces no note. So its answer asks to replace one that says
/// otherwise, where the caller can and where it replaced no decision either.
#[tokio::test]
async fn a_first_decision_asks_to_replace_a_note_that_says_otherwise() {
    let env = Env::new("proxiima_decision_beside_note")
        .await
        .expect("PG required for tests");
    let result: TestResult = async {
        let closes = |day: &str, supersedes: Option<&str>| {
            json!({"statement": format!("The shop closes on {day}."), "supersedes": supersedes,
                   "rests_on": [{"said": format!("We close on {day}."), "speaker": "person"}],
                   "idempotency_key": day})
        };
        let first = env.call("core_decide", closes("Mondays", None)).await?;
        let asked = first["before_you_answer"].as_str().ok_or("asks")?;
        assert_eq!(
            asked,
            "If a note says otherwise, it still stands: replace it with core_remember and \
             `supersedes`, so that no outdated one is left."
        );

        let decided = handle_of(&first)?;
        let next = env
            .call("core_decide", closes("Tuesdays", Some(&decided)))
            .await?;
        let replay = env.call("core_decide", closes("Mondays", None)).await?;
        let decides_only = super::host_authz(&env.owner, super::palette_of(&["core_decide"]));
        let alone = env
            .call_as_member(
                env.owner,
                &decides_only,
                "core_decide",
                closes("Fridays", None),
            )
            .await?;
        for answer in [next, replay, alone] {
            assert!(answer["handle"].is_string(), "{answer}");
            assert_eq!(answer.get("before_you_answer"), None, "{answer}");
        }
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("the answer to a decision");
}

/// Nobody is sent to a tool they are not offered, or to a space they only read.
#[tokio::test]
async fn a_decision_on_a_note_the_caller_cannot_replace_is_refused_without_advice() -> TestResult {
    let shop =
        Shop::with_roles("proxiima_decision_on_a_note", Role::viewer(), Role::admin()).await?;
    let note =
        |space: Value| json!({"title": "Shop hours", "body": "Closed on Mondays.", "space": space});
    let own = handle_of(&shop.call("core_remember", note(Value::Null)).await?)?;
    let in_group = note(json!(shop.group.into_inner()));
    let theirs = shop
        .env
        .call_as_member(shop.colleague, &shop.theirs, "core_remember", in_group)
        .await?;
    let decides_only = super::host_authz(&shop.person, super::palette_of(&["core_decide"]));
    for (caller, named, advised) in [
        (&shop.me, &own, true),
        (&shop.me, &handle_of(&theirs)?, false),
        (&decides_only, &own, false),
    ] {
        let decision = json!({"statement": "The shop closes on Tuesdays.", "supersedes": named});
        let refused = shop
            .env
            .call_as_member(shop.person, caller, DECIDE, decision)
            .await
            .expect_err("a note is no decision");
        assert_eq!(refused.kind(), CoreMcpErrorKind::InvalidInput, "{refused}");
        let message = refused.to_string();
        assert!(
            message.contains("must name a live core/decision-v1 Fact"),
            "{message}"
        );
        assert_eq!(message.contains("core_remember"), advised, "{message}");
    }
    shop.env.shutdown().await;
    Ok(())
}
