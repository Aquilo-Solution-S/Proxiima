//! A person hands a decision to their group with the sentences they tick,
//! and the group learns of the others that they exist
//! (`Proxiima.OwnerAuthority.shareOrder`).

use std::collections::BTreeSet;
use std::sync::Mutex;

use proxiima::spiice::{
    AuthorizationHook, AuthzInput, AuthzOperation, AuthzVeto, EraseMode, SeriesEraseError,
    SeriesEraseRefusalKind, SeriesSelection,
};
use proxiima_core::Relation;
use serde_json::{Value, json};

use super::decisions::erase_cause::{
    DELETED, TAKEN_BACK, assert_given_words_remain, conversation, memory,
};
use super::decisions::{
    CONVERSATION, DECIDE, FIFTEEN, QUEUE, SLOTS, Shop, TestResult, slot, someone, texts,
};
use super::goal_evidence_kinds::handle_of;
use super::{AuthPath, AuthzContext, OwnerId, ResolvedAuthz, Role, Uuid, space_authz};

const SHARE: &str = "core_share";
const PREVIEW: &str = "core_preview_share";

/// People whose shares the host keeps for themselves. Each test uses fresh
/// people, so two tests never meet here.
static HELD: Mutex<Vec<OwnerId>> = Mutex::new(Vec::new());
/// Every share the hook was asked: who, what `give` named.
static ASKED: Mutex<Vec<(OwnerId, Vec<Uuid>)>> = Mutex::new(Vec::new());
/// What happens once after a person's share was judged and before it writes:
/// the host is asked last.
static MEANWHILE: Mutex<Vec<(OwnerId, Act)>> = Mutex::new(Vec::new());
type Act = Box<dyn FnOnce() + Send>;

#[derive(Debug)]
pub(super) struct ShareHook;

impl AuthorizationHook for ShareHook {
    fn veto(&self, input: &AuthzInput<'_>) -> Result<(), AuthzVeto> {
        let AuthzOperation::DecisionShare { give, .. } = &input.operation else {
            return Ok(());
        };
        ASKED
            .lock()
            .expect("asked")
            .push((*input.resolved, give.clone()));
        if HELD.lock().expect("held").contains(input.resolved) {
            return Err(AuthzVeto("the person confirms a share".into()));
        }
        let meanwhile = {
            let mut waiting = MEANWHILE.lock().expect("meanwhile");
            let at = waiting.iter().position(|(who, _)| who == input.resolved);
            at.map(|at| waiting.swap_remove(at).1)
        };
        if let Some(act) = meanwhile {
            act();
        }
        Ok(())
    }
}

/// What one reader gets of a decision.
struct Reads {
    answers: String,
    rows: String,
    /// The refused reads, with names for the ids. A wrong address is refused
    /// too and shows nothing, so the test says which refusals it expects.
    refused: BTreeSet<String>,
}

/// `reads` were refused where `expected` says and nowhere else.
fn assert_refused(name: &str, reads: &Reads, expected: &[&[&str]]) {
    let refused: BTreeSet<_> = reads.refused.iter().map(String::as_str).collect();
    let expected: BTreeSet<_> = expected.iter().copied().flatten().copied().collect();
    assert_eq!(refused, expected, "{name}");
}

fn refused(answer: &Value) -> Vec<&str> {
    answer["refusals"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|refusal| refusal["code"].as_str().unwrap())
        .collect()
}

impl Shop {
    /// A person who writes in the group and does not run it.
    async fn as_editor(prefix: &str) -> TestResult<Self> {
        let shop = Self::with_roles(prefix, Role::editor(), Role::admin()).await?;
        shop.store(Relation::Editor).await?;
        Ok(shop)
    }

    /// Make `relation` the person's stored membership in the group.
    async fn store(&self, relation: Relation) -> TestResult {
        self.env
            .store_relation(self.person, self.group, relation)
            .await
    }

    async fn share(&self, decision: &str, give: &[&str]) -> TestResult<Value> {
        self.call(
            SHARE,
            json!({"action": "share", "decision": decision, "give": give,
                   "to": self.group.into_inner()}),
        )
        .await
    }

    async fn preview(&self, decision: &str) -> TestResult<Value> {
        self.call(
            PREVIEW,
            json!({"decision": decision, "to": self.group.into_inner()}),
        )
        .await
    }

    async fn give(&self, decision: &str, sentence: &str) -> TestResult<Value> {
        self.call(
            SHARE,
            json!({"action": "give", "decision": decision, "sentence": sentence}),
        )
        .await
    }

    async fn take_back(&self, decision: &str, sentence: &str) -> TestResult<Value> {
        self.call(
            SHARE,
            json!({"action": "take_back", "decision": decision, "sentence": sentence}),
        )
        .await
    }

    /// A private correction of `decision` with one new sentence.
    async fn correct(&self, decision: &str, statement: &str, said: &str) -> TestResult<Value> {
        self.call(
            DECIDE,
            json!({"statement": statement, "supersedes": decision,
                   "rests_on": [{"said": said, "speaker": "person",
                                 "conversation_id": CONVERSATION}]}),
        )
        .await
    }

    /// `reader` guesses the conversation, the turn and the sentences of a
    /// decision, and reads the conversation by each. The answer is the one
    /// for an id nobody ever used.
    async fn conversation_tells_nothing(
        &self,
        (name, (reader, authz)): (&str, (OwnerId, &ResolvedAuthz)),
        ids: &[&str],
    ) -> TestResult {
        let read = async |uri: String| match self.env.read_as_member(reader, authz, &uri).await {
            Ok(answer) => answer.to_string(),
            Err(error) => format!("{error:?}"),
        };
        let (person, group) = (self.person.into_inner(), self.group.into_inner());
        let conversation = CONVERSATION.replace('/', "%2F");
        let mut guesses = vec![
            (CONVERSATION, "codex/none", format!("id={conversation}")),
            (
                CONVERSATION,
                "codex/none",
                format!("id={conversation}&space={group}"),
            ),
            (
                CONVERSATION,
                "codex/none",
                format!("id={conversation}&space={person}"),
            ),
        ];
        let ours = self.env.engine().store_number();
        let made_up = ids
            .iter()
            .map(|id| {
                // A turn names its store, a sentence's id is random.
                let turn = proxiima_core::memory_store_number(Uuid::parse_str(id)?) == ours;
                Ok(if turn {
                    proxiima_core::new_memory_uuid(ours).to_string()
                } else {
                    Uuid::new_v4().to_string()
                })
            })
            .collect::<TestResult<Vec<_>>>()?;
        for (id, made_up) in ids.iter().zip(&made_up) {
            guesses.push((*id, made_up.as_str(), format!("from={id}")));
        }
        for (real, made_up, query) in guesses {
            let encoded = |text: &str| text.replace('/', "%2F");
            let known = read(format!("proxiima://conversation?{query}")).await;
            let other = query.replace(&encoded(real), &encoded(made_up));
            let unknown = read(format!("proxiima://conversation?{other}")).await;
            assert_eq!(known.replace(real, made_up), unknown, "{name}: {query}");
        }
        Ok(())
    }

    /// Everything the reads of `reader` answer about `decision`, refusals
    /// included. A read tool or resource this does not know fails the test
    /// until it is added here. Beside them the rows of the decision tables
    /// row security shows them.
    #[allow(clippy::too_many_lines)] // one arm for every read there is
    async fn all_reads(
        &self,
        (reader, authz): (OwnerId, &ResolvedAuthz),
        decision: &str,
        goal: &str,
    ) -> TestResult<Reads> {
        let mut answers = Vec::new();
        let mut refused = BTreeSet::new();
        let named = |read: &str| {
            read.replace(decision, "DECISION")
                .replace(goal, "GOAL")
                .replace(&self.group.into_inner().to_string(), "GROUP")
        };
        for resource in proxiima_core::all_core_resources() {
            let uris = match resource.uri_template {
                "proxiima://schemas{?kind}" => vec!["proxiima://schemas".to_owned()],
                "proxiima://schema/{schema_id}/{schema_version}" => {
                    vec!["proxiima://schema/core/decision-v1/1".to_owned()]
                }
                "proxiima://tools" => vec!["proxiima://tools".to_owned()],
                "proxiima://graph" => vec!["proxiima://graph".to_owned()],
                "proxiima://memory/{id}{?neighbor_edges,version,space}" => vec![
                    format!("proxiima://memory/{decision}"),
                    format!("proxiima://memory/{decision}?version=head"),
                    format!("proxiima://memory/{decision}?neighbor_edges=all"),
                ],
                "proxiima://memories{?ids,version}" => vec![
                    format!("proxiima://memories?ids={decision}"),
                    format!("proxiima://memories?ids={decision}&version=head"),
                ],
                // By a conversation or a turn: `conversation_tells_nothing`.
                "proxiima://conversation{?id,space,from,limit,cursor}" => {
                    vec![format!("proxiima://conversation?from={decision}")]
                }
                "proxiima://memory/{id}/impact{?depth,limit,cursor}" => {
                    vec![format!("proxiima://memory/{decision}/impact")]
                }
                "proxiima://memory/{id}/why" => vec![format!("proxiima://memory/{decision}/why")],
                "proxiima://memory/{id}/lineage{?direction,depth,limit,cursor,edges}" => [
                    "ancestors",
                    "descendants",
                ]
                .map(|direction| {
                    format!("proxiima://memory/{decision}/lineage?direction={direction}&edges=all")
                })
                .to_vec(),
                "proxiima://goals{?state,space,limit,cursor,include_text}" => {
                    vec![
                        "proxiima://goals".to_owned(),
                        "proxiima://goals?include_text=true".to_owned(),
                    ]
                }
                "proxiima://goal/{id}" => vec![format!("proxiima://goal/{goal}")],
                "proxiima://goal/{id}/versions{?limit,cursor}" => {
                    vec![format!("proxiima://goal/{goal}/versions")]
                }
                "proxiima://goal/{id}/surroundings{?depth,limit,cursor,version}" => {
                    vec![
                        format!("proxiima://goal/{goal}/surroundings"),
                        format!("proxiima://goal/{goal}/surroundings?version=head&depth=3"),
                    ]
                }
                "proxiima://memories/counts{?space}" => {
                    vec!["proxiima://memories/counts".to_owned()]
                }
                "proxiima://memories/retracted-grounds{?space,kind,limit,cursor}" => {
                    vec!["proxiima://memories/retracted-grounds".to_owned()]
                }
                "proxiima://memories/forgotten{?space,limit,cursor}" => {
                    vec!["proxiima://memories/forgotten".to_owned()]
                }
                "proxiima://how-to" => vec!["proxiima://how-to".to_owned()],
                other => panic!("{other} is a read this test does not make"),
            };
            for uri in uris {
                answers.push(match self.env.read_as_member(reader, authz, &uri).await {
                    Ok(answer) => format!("{uri}: {answer}"),
                    Err(error) => {
                        refused.insert(named(&uri));
                        format!("{uri}: {error:?}")
                    }
                });
            }
        }
        let registry = self.env.engine().registry();
        let tools: Vec<_> = registry
            .mcp_tool_ids()
            .into_iter()
            .filter(|name| {
                registry
                    .mcp_tool(name)
                    .is_some_and(proxiima_core::ToolDescriptor::is_read_only)
            })
            .collect();
        for tool in tools {
            let calls = match tool.as_str() {
                "core_search_memories" => vec![
                    json!({"query": "people outside", "all_spaces": true, "include_body": true}),
                    json!({"query": "pickup slots", "all_spaces": true, "include_body": true,
                           "neighbor_edges": "all"}),
                    json!({"schema_id": "core/decision-v1", "all_spaces": true,
                           "include_body": true, "order": "recency"}),
                ],
                "core_recall" => vec![
                    json!({"query": "people outside"}),
                    json!({"query": "pickup slots", "space": self.group.into_inner()}),
                    json!({"subjects": [decision]}),
                ],
                "core_think" => vec![json!({"seeds": [decision]})],
                "core_memory_spaces" | "core_retention" => vec![json!({})],
                "core_list_members" => vec![json!({"group": self.group.into_inner()})],
                "core_fact" => vec![
                    json!({"action": "citation_of_fact", "fact": decision}),
                    json!({"action": "facts_citing_object", "cited_object_id": decision}),
                ],
                "core_read_url" => vec![json!({"memory": decision})],
                PREVIEW => vec![
                    json!({"decision": decision}),
                    json!({"decision": decision, "to": self.group.into_inner()}),
                ],
                other => panic!("{other} is a read this test does not make"),
            };
            for args in calls {
                answers.push(
                    match self
                        .env
                        .call_as_member(reader, authz, &tool, args.clone())
                        .await
                    {
                        Ok(answer) => format!("{tool} {args}: {answer}"),
                        Err(error) => {
                            refused.insert(named(&format!("{tool} {args}")));
                            format!("{tool} {args}: {error:?}")
                        }
                    },
                );
            }
        }
        let rows = self.rows_under_policies(authz).await?;
        Ok(Reads {
            answers: answers.join("\n"),
            rows,
            refused,
        })
    }

    /// A Goal of the group that publishes `decision` to a guest.
    async fn group_goal(&self, decision: &str) -> TestResult<(String, OwnerId)> {
        let space = self.group.into_inner();
        let target = handle_of(
            &self
                .colleague_calls(
                    "core_interpret",
                    json!({"claim": "The queue is too long", "confidence": 80,
                           "subjects": [decision], "space": space}),
                )
                .await?,
        )?;
        let goal = self
            .colleague_calls(
                "core_goal",
                json!({"action": "set", "schema_id": "core/simple-text-v1",
                       "title": "No queue on the 24th", "text": "No queue", "body": {},
                       "evidence": [decision], "motivated_by": [target], "space": space,
                       "idempotency_key": "no-queue"}),
            )
            .await?;
        let guest = someone();
        self.colleague_calls(
            "core_goal",
            json!({"action": "grant_access", "goal": goal["goal_handle"],
                   "subject": guest.into_inner(), "read_ceiling": "Perspective",
                   "write_ceiling": "None", "works_goals": false, "manage": false}),
        )
        .await?;
        self.colleague_calls(
            "core_goal",
            json!({"action": "publish", "goal": goal["goal_handle"],
                   "memory": decision, "permitted_use": "Read"}),
        )
        .await?;
        Ok((handle_of(&goal)?, guest))
    }
}

/// The acceptance of the share: a member who does not run the group ticks one
/// of two sentences, and no read of anybody else tells more of the other than
/// that there is one.
#[tokio::test]
#[allow(clippy::too_many_lines)] // one decision, every reader and every read
async fn share_with_one_ticked_sentence_tells_nobody_the_other() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_reads").await?;
    let (made, turn) = shop.slots().await?;
    let decision = handle_of(&made)?;
    let (hidden, ticked) = (slot(&made, 0), slot(&made, 1));
    let private = shop.rows(shop.person).await?;

    let done = shop.share(&decision, &[&ticked]).await?;
    assert_eq!(
        done,
        json!({"shared": true, "changed": true, "given": 1, "withheld": 1})
    );
    let (goal, guest) = shop.group_goal(&decision).await?;

    let withheld = ["forty", "forti", "2026-03-02", CONVERSATION, &turn, &hidden];
    let member = someone();
    let reads = shop
        .env
        .stored_in(member, shop.group, Role::viewer())
        .await?;
    // The person themselves reads every one of them, so the search can fail.
    // The stem is in no answer; the rows had it.
    assert!(private.contains("forti"), "{private}");
    // A decision is no turn, and its schema publishes no JSON schema.
    let nobody = [
        "proxiima://conversation?from=DECISION",
        "proxiima://schema/core/decision-v1/1",
    ];
    // For an admin alone.
    let members = r#"core_list_members {"group":"GROUP"}"#;
    // The group's space and what its Facts cite, for a reader who is not in it.
    let citation = r#"core_fact {"action":"citation_of_fact","fact":"DECISION"}"#;
    let space = r#"core_recall {"query":"pickup slots","space":"GROUP"}"#;
    let own = shop
        .all_reads((shop.person, &shop.me), &decision, &goal)
        .await?;
    assert_refused("the person", &own, &[&nobody, &[members]]);
    let own = own.answers + &own.rows;
    for trace in withheld.into_iter().filter(|trace| *trace != "forti") {
        assert!(own.contains(trace), "the person reads no {trace}: {own}");
    }

    let guest_reads = space_authz(guest, vec![guest], Role::viewer());
    let left = someone();
    let former = shop.env.stored_in(left, shop.group, Role::viewer()).await?;
    shop.env.revoke(&former).await?;
    let former = space_authz(left, vec![left], Role::viewer());
    let outside = [
        members,
        space,
        citation,
        r#"core_think {"seeds":["DECISION"]}"#,
        "proxiima://goal/GOAL",
        "proxiima://goal/GOAL/surroundings",
        "proxiima://goal/GOAL/surroundings?version=head&depth=3",
        "proxiima://goal/GOAL/versions",
        "proxiima://memory/DECISION",
        "proxiima://memory/DECISION/impact",
        "proxiima://memory/DECISION/lineage?direction=ancestors&edges=all",
        "proxiima://memory/DECISION/lineage?direction=descendants&edges=all",
        "proxiima://memory/DECISION/why",
        "proxiima://memory/DECISION?neighbor_edges=all",
        "proxiima://memory/DECISION?version=head",
    ];
    for (name, reader, sees, refused) in [
        ("a member", (member, &reads), true, &[members][..]),
        ("an admin", (shop.colleague, &shop.theirs), true, &[]),
        (
            "a guest of the Goal",
            (guest, &guest_reads),
            false,
            &[members, space, citation],
        ),
        ("a former member", (left, &former), false, &outside),
    ] {
        let reads = shop.all_reads(reader, &decision, &goal).await?;
        assert_refused(name, &reads, &[&nobody, refused]);
        let Reads { answers, rows, .. } = reads;
        for trace in withheld {
            // The rows keep the random id of a blank sentence: with the
            // sentence for a member, in the list of the decision for a guest.
            let lists = sees || reader.0 == guest;
            let seen = if lists && trace == hidden {
                answers.clone()
            } else {
                format!("{answers}\n{rows}")
            };
            assert!(
                !seen.contains(trace),
                "{name} reads {trace}: {}",
                seen.lines()
                    .filter(|line| line.contains(trace))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
        }
        assert_eq!(
            (answers.contains(FIFTEEN), rows.contains(FIFTEEN)),
            (sees, sees),
            "{name} and the ticked sentence"
        );
        shop.conversation_tells_nothing((name, reader), &[&turn, &hidden, &ticked])
            .await?;
    }
    for text in [shop.export(shop.group).await?, shop.rows(shop.group).await?] {
        assert!(text.contains(FIFTEEN), "{text}");
        for trace in withheld {
            // The blank row keeps its random id and nothing else.
            assert!(trace == hidden || !text.contains(trace), "{trace}: {text}");
        }
    }

    let why = shop
        .env
        .read_as_member(member, &reads, &format!("proxiima://memory/{decision}/why"))
        .await?;
    assert_eq!(
        why["sentences"],
        json!({"state": "recorded", "not_readable": 1, "items": [
            {"text": FIFTEEN, "speaker": "person", "proof": "noted",
             "said_at": null, "tool": null}]})
    );
    let found = shop.found((member, &reads), "make it 15").await?;
    assert_eq!(found, [decision.as_str()], "found by the ticked words");

    // Words given out of a stored turn open neither it nor its conversation.
    let proven = shop
        .call(
            DECIDE,
            json!({"statement": "Open a second counter",
                   "rests_on": [{"turn": turn, "anchor": "forty people"}]}),
        )
        .await?;
    let (second, given) = (handle_of(&proven)?, slot(&proven, 0));
    shop.share(&second, &[&given]).await?;
    let why = shop
        .env
        .read_as_member(member, &reads, &format!("proxiima://memory/{second}/why"))
        .await?;
    assert_eq!(texts(&why), [QUEUE]);
    for id in [CONVERSATION, &turn, &given] {
        assert!(!why.to_string().contains(id), "{id}: {why}");
    }
    shop.conversation_tells_nothing(
        ("a member with its words", (member, &reads)),
        &[&turn, &given],
    )
    .await?;
    let own = format!("proxiima://conversation?from={turn}");
    let own = shop.env.read_as_member(shop.person, &shop.me, &own).await?;
    assert!(
        own.to_string().contains("forty"),
        "the person reads it: {own}"
    );
    shop.env.shutdown().await;
    Ok(())
}

/// `Proxiima.Decisions.give` for the tool, one case per row.
#[tokio::test]
#[allow(clippy::too_many_lines)] // one arm for every case of the ledger
async fn share_give_matches_ledger_vectors() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_give").await?;
    let vectors: Value =
        serde_json::from_str(include_str!("../../../../core/tests/ledger_vectors.json"))?;
    let cases = vectors["Proxiima.Decisions.give"].as_array().unwrap();
    assert_eq!(cases.len(), 10);
    for (minute, row) in (10_u8..).zip(cases) {
        let case = row["in"][0].as_str().unwrap();
        let other = "[copy of an answer in codex/0000] Fine.";
        let turn = shop.turn("user", minute, other).await?;
        let made = shop
            .call(
                DECIDE,
                json!({"statement": format!("Rule {minute}"), "rests_on": [
                    {"said": "Shall we?", "speaker": "agent"},
                    {"said": "Yes.", "speaker": "person", "answers": 0},
                    {"turn": turn, "anchor": "Fine"},
                ]}),
            )
            .await?;
        let mut decision = handle_of(&made)?;
        // In the order said: the stored turn is older than the exchange.
        let (copied, question, answer) = (slot(&made, 0), slot(&made, 1), slot(&made, 2));
        let mut sentence = question;
        if case != "withAPerson" {
            assert_eq!(shop.share(&decision, &[]).await?["shared"], true);
        }
        let mut caller = (shop.person, shop.me.clone());
        let expected = match case {
            "mine" => None,
            "mineAsViewer" => {
                caller.1 = space_authz(shop.person, vec![shop.group], Role::viewer());
                None
            }
            // They left the group.
            "mineAndUnreadable" => {
                shop.env.revoke(&shop.me).await?;
                caller.1 = space_authz(shop.person, vec![], Role::viewer());
                Some("not_yours")
            }
            "withAPerson" => Some("not_shared"),
            "heldElsewhere" => {
                // An admin moved a colleague's correction to a group of its
                // own. It lists a sentence that stays where it is.
                let theirs = shop
                    .colleague_calls(
                        DECIDE,
                        json!({"statement": "Theirs", "supersedes": decision}),
                    )
                    .await?;
                decision = handle_of(&theirs)?;
                let other = OwnerId::from(proxiima_core::GroupId::new(Uuid::now_v7()));
                let admin = shop
                    .env
                    .stored_in(shop.colleague, other, Role::admin())
                    .await?;
                let moved = json!({"action": "transfer_to_owner", "entity": decision,
                                   "to_owner": other.into_inner()});
                shop.env
                    .call_as_member(shop.colleague, &admin, "core_transfer", moved)
                    .await?;
                caller.1 = space_authz(shop.person, vec![shop.group, other], Role::viewer());
                Some("held_elsewhere")
            }
            "hostVeto" => {
                HELD.lock().unwrap().push(shop.person);
                Some("held_for_person")
            }
            "questionWithheld" => {
                sentence = answer;
                Some("question_not_given")
            }
            "wordsDeleted" => {
                shop.delete_sentence(&sentence).await?;
                Some("sentence_gone")
            }
            "namesOtherConversation" => {
                sentence = copied;
                Some("names_other_conversation")
            }
            // The admin of the group: not theirs to share, nor to give.
            "anothers" => {
                caller = (shop.colleague, shop.theirs.clone());
                Some("not_yours")
            }
            unknown => panic!("unknown case {unknown}"),
        };
        let before = shop.rows(shop.group).await?;
        let answer = shop
            .env
            .call_as_member(
                caller.0,
                &caller.1,
                SHARE,
                json!({"action": "give", "decision": decision, "sentence": sentence}),
            )
            .await?;
        assert_eq!(answer["given"], row["out"], "{case}: {answer}");
        assert_eq!(refused(&answer).first().copied(), expected, "{case}");
        let after = shop.rows(shop.group).await?;
        assert_eq!(before != after, answer["changed"] == true, "{case}");
        HELD.lock().unwrap().retain(|held| *held != shop.person);
        shop.store(Relation::Editor).await?;
    }

    // An admin who wrote the group a decision of their own names a sentence
    // of somebody else in it.
    let theirs = shop
        .colleague_calls(
            DECIDE,
            json!({"statement": "We close at 18:00",
                   "rests_on": [{"said": "Close at six.", "speaker": "person"}]}),
        )
        .await?;
    let theirs = handle_of(&theirs)?;
    shop.colleague_calls(
        SHARE,
        json!({"action": "share", "decision": theirs, "give": [],
               "to": shop.group.into_inner()}),
    )
    .await?;
    let mine = shop
        .correct(&theirs, "We close at 19:00", "Make it 19:00.")
        .await?;
    let done = shop
        .call(
            SHARE,
            json!({"action": "share", "to": shop.group.into_inner(),
                   "decision": mine["handle"], "give": []}),
        )
        .await?;
    for args in [
        json!({"action": "give", "decision": done["handle"], "sentence": slot(&mine, 0)}),
        json!({"action": "share", "to": shop.group.into_inner(),
               "decision": theirs, "give": [slot(&mine, 0)]}),
    ] {
        let answer = shop.colleague_calls(SHARE, args).await?;
        assert_eq!(refused(&answer), ["not_the_sayer"], "{answer}");
    }
    shop.env.shutdown().await;
    Ok(())
}

/// A preview refuses the group as the share would, and does not offer it.
async fn previews_no_group(
    shop: &Shop,
    authz: &ResolvedAuthz,
    decision: &str,
    name: &str,
) -> TestResult {
    for to in [Some(shop.group.into_inner()), None] {
        let mut ask = json!({"decision": decision});
        if let Some(to) = to {
            ask["to"] = json!(to);
        }
        let sheet = shop
            .env
            .call_as_member(shop.person, authz, PREVIEW, ask)
            .await?;
        assert_eq!(sheet["can_share"], false, "{name}, {to:?}: {sheet}");
        assert_eq!(refused(&sheet), ["no_write_role"], "{name}, {to:?}");
        assert!(
            sheet["destinations"].as_array().is_none_or(Vec::is_empty),
            "{name}: {sheet}"
        );
    }
    Ok(())
}

/// `Proxiima.OwnerAuthority.an_editor_shares_and_a_viewer_does_not`, by the
/// role the request carries and by the stored one.
#[tokio::test]
async fn share_needs_a_role_that_writes_in_the_group() -> TestResult {
    let shop = Shop::with_roles("proxiima_share_roles", Role::viewer(), Role::admin()).await?;
    shop.store(Relation::Viewer).await?;
    let (made, _) = shop.slots().await?;
    let decision = handle_of(&made)?;
    let before = shop.rows(shop.person).await?;
    let alone = space_authz(shop.person, vec![], Role::viewer());
    let sealed_editor = space_authz(shop.person, vec![shop.group], Role::editor());
    let share = json!({"action": "share", "decision": decision, "give": [],
                       "to": shop.group.into_inner()});
    for (name, authz) in [
        ("a viewer", &shop.me),
        ("a viewer by the stored role alone", &alone),
        // The request still says editor and the store says viewer.
        ("a demoted editor", &sealed_editor),
    ] {
        let answer = shop
            .env
            .call_as_member(shop.person, authz, SHARE, share.clone())
            .await?;
        assert_eq!(answer["shared"], false, "{name}: {answer}");
        assert_eq!(refused(&answer), ["no_write_role"], "{name}");
        assert_eq!(shop.rows(shop.person).await?, before, "{name}");
        previews_no_group(&shop, authz, &decision, name).await?;
    }
    // The session still says viewer, and the store says editor.
    shop.store(Relation::Editor).await?;
    let answer = shop.call(SHARE, share.clone()).await?;
    assert_eq!(refused(&answer), ["no_write_role"], "{answer}");
    previews_no_group(&shop, &shop.me, &decision, "a promoted viewer").await?;
    assert_eq!(shop.rows(shop.person).await?, before);
    // The session still says editor, and the person left the group.
    shop.env.revoke(&sealed_editor).await?;
    previews_no_group(&shop, &sealed_editor, &decision, "a former editor").await?;
    let preview = shop.preview(&decision).await?;
    assert_eq!(preview["can_share"], false);
    assert_eq!(refused(&preview), ["no_write_role"], "{preview}");

    // An unknown group, another person's space and one's own take nothing.
    for to in [
        Uuid::now_v7(),
        shop.colleague.into_inner(),
        shop.person.into_inner(),
    ] {
        let answer = shop
            .call(
                SHARE,
                json!({"action": "share", "decision": decision, "give": [], "to": to}),
            )
            .await?;
        assert_eq!(refused(&answer), ["no_write_role"], "{to}: {answer}");
    }

    // Stored as an editor, the person shares from a session that names no
    // group.
    shop.store(Relation::Editor).await?;
    let listed = shop
        .env
        .call_as_member(shop.person, &alone, PREVIEW, json!({"decision": decision}))
        .await?;
    assert_eq!(
        listed["destinations"],
        json!([{"kind": "group", "owner": shop.group.into_inner()}]),
        "{listed}"
    );
    let done = shop
        .env
        .call_as_member(shop.person, &alone, SHARE, share)
        .await?;
    assert_eq!(done["shared"], true, "{done}");
    shop.env.shutdown().await;
    Ok(())
}

/// A session that names no group shares by the stored membership. The call
/// after a lost reply answers as the first one did, and one more sentence is
/// given, for a decision and for a correction of it.
#[tokio::test]
async fn share_by_the_stored_membership_can_be_repeated() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_stored").await?;
    let alone = space_authz(shop.person, vec![shop.person], Role::viewer());
    let ask = async |args: Value| {
        shop.env
            .call_as_member(shop.person, &alone, SHARE, args)
            .await
    };
    let (made, _) = shop.slots().await?;
    let decision = handle_of(&made)?;
    let share = json!({"action": "share", "decision": decision, "give": [slot(&made, 0)],
                       "to": shop.group.into_inner()});
    // The call twice, and `more` given to the version it answered.
    let twice = async |share: Value, more: String| -> TestResult<String> {
        let first = ask(share.clone()).await?;
        assert_eq!(first["shared"], true, "{first}");
        let mut again = ask(share.clone()).await?;
        assert_eq!(again["changed"], false, "{again}");
        again["changed"] = json!(true);
        assert_eq!(again, first);
        let handle = first["handle"].as_str().or(share["decision"].as_str());
        let held = handle.ok_or("a decision")?.to_owned();
        let give = json!({"action": "give", "decision": held, "sentence": more});
        let given = ask(give).await?;
        assert_eq!(given["given"], true, "{given}");
        assert_eq!(given["changed"], true, "{given}");
        Ok(held)
    };
    twice(share, slot(&made, 1)).await?;
    let ours = shop.correct(&decision, "Mine", "Because of me.").await?;
    let share = json!({"action": "share", "to": shop.group.into_inner(),
                       "decision": ours["handle"], "give": [slot(&made, 0)]});
    let joined = twice(share, slot(&ours, 2)).await?;
    let read = texts(&shop.colleague_why(&joined).await?).len();
    assert_eq!(read, 2);
    shop.env.shutdown().await;
    Ok(())
}

/// Rows that name a question their space has no words of.
const NAMES_A_WITHHELD_QUESTION: &str = "SELECT count(*)
   FROM proxiima_core.decision_sentence s
  WHERE s.answers IS NOT NULL
    AND NOT EXISTS (SELECT 1 FROM proxiima_core.decision_sentence q
                     WHERE q.slot = s.answers AND q.owner_id = s.owner_id
                       AND q.words IS NOT NULL)";

/// `Proxiima.Decisions.an_answer_waits_for_its_question` and
/// `Proxiima.Decisions.a_question_taken_back_takes_its_answers`, as a
/// colleague reads them, and in the rows and the export of the group.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn share_question_and_answer_move_together() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_answers").await?;
    let said = json!([
        {"said": "The door is stuck.", "speaker": "person"},
        {"said": "Stay open until 17:00?", "speaker": "agent"},
        {"said": "Yes.", "speaker": "person", "answers": 1},
    ]);
    let made = shop
        .call(
            DECIDE,
            json!({"statement": "Open until 17:00", "rests_on": said}),
        )
        .await?;
    let decision = handle_of(&made)?;
    let (first, question, yes) = (slot(&made, 0), slot(&made, 1), slot(&made, 2));

    let answer = shop.share(&decision, &[&yes]).await?;
    assert_eq!(
        answer,
        json!({"shared": false,
               "refusals": [{"code": "question_not_given", "sentence": yes}]})
    );
    let chosen = shop
        .call(
            PREVIEW,
            json!({"decision": decision,
                   "to": shop.group.into_inner(), "give": [yes]}),
        )
        .await?;
    assert_eq!(chosen["can_share"], false);
    assert_eq!(chosen["refusals"], answer["refusals"]);
    assert_eq!(chosen["sentences"][2]["ticked"], true);
    assert_eq!(chosen["sentences"][2].get("blocked"), None);

    let done = shop.share(&decision, &[&question, &yes]).await?;
    assert_eq!((&done["given"], &done["withheld"]), (&json!(2), &json!(1)));
    let why = shop.colleague_why(&decision).await?;
    assert_eq!(why["sentences"]["items"][1]["answers"], 0, "{why}");

    // The same decision without the first sentence reads the same but for
    // the count.
    let plain = shop
        .call(
            DECIDE,
            json!({"statement": "Open until 17:00", "rests_on": [
                {"said": "Stay open until 17:00?", "speaker": "agent"},
                {"said": "Yes.", "speaker": "person", "answers": 0},
            ]}),
        )
        .await?;
    let other = handle_of(&plain)?;
    shop.share(&other, &[&slot(&plain, 0), &slot(&plain, 1)])
        .await?;
    let other = shop.colleague_why(&other).await?;
    assert_eq!(why["sentences"]["items"], other["sentences"]["items"]);
    assert_eq!(why["sentences"]["not_readable"], 1);
    assert_eq!(other["sentences"]["not_readable"], 0);

    // An answer goes back alone; its question takes it along.
    assert_eq!(
        shop.take_back(&decision, &yes).await?,
        json!({"given": false, "changed": true})
    );
    assert_eq!(
        texts(&shop.colleague_why(&decision).await?),
        ["Stay open until 17:00?"]
    );
    assert_eq!(
        shop.give(&decision, &yes).await?,
        json!({"given": true, "changed": true})
    );
    assert_eq!(
        shop.take_back(&decision, &question).await?,
        json!({"given": false, "changed": true, "also": [yes]})
    );
    let after = shop.colleague_why(&decision).await?;
    assert_eq!(
        after["sentences"],
        json!({"state": "recorded", "not_readable": 3, "items": []})
    );
    assert_eq!(shop.give(&decision, &first).await?["changed"], true);
    let withheld = format!("\"answers\":\"{question}\"");
    let told = async || -> TestResult<[bool; 3]> {
        let texts = [
            shop.rows(shop.group).await?,
            shop.export(shop.group).await?,
            shop.rows(shop.person).await?,
        ];
        Ok(texts.map(|text| text.replace(' ', "").contains(&withheld)))
    };
    assert_eq!(told().await?, [false, false, true], "taken back");
    shop.give(&decision, &question).await?;
    assert_eq!(
        told().await?,
        [false, false, true],
        "the answer is withheld"
    );
    shop.give(&decision, &yes).await?;
    assert_eq!(told().await?, [true, true, true], "both are given");
    assert_eq!(shop.count(NAMES_A_WITHHELD_QUESTION).await?, 0);
    shop.take_back(&decision, &question).await?;
    assert_eq!(told().await?, [false, false, true], "taken back again");
    assert_eq!(shop.count(NAMES_A_WITHHELD_QUESTION).await?, 0);
    shop.env.shutdown().await;
    Ok(())
}

/// What a share sheet shows, from the first look to a changed choice.
#[tokio::test]
async fn share_preview_is_what_the_share_does() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_preview").await?;
    let (made, _) = shop.slots().await?;
    let first = handle_of(&made)?;
    let next = shop
        .call(
            DECIDE,
            json!({"statement": "Pickup slots are 10 minutes", "supersedes": first,
                   "rests_on": [{"said": "[copy of an answer in codex/0000] Ten.",
                                 "speaker": "person"}]}),
        )
        .await?;
    let decision = handle_of(&next)?;
    let before = (shop.rows(shop.person).await?, shop.rows(shop.group).await?);
    let sheet = shop.preview(&decision).await?;
    let group = json!({"kind": "group", "owner": shop.group.into_inner()});
    assert_eq!(
        sheet,
        json!({"can_share": true, "shared": false, "to": group,
            "goes": {"statement": "Pickup slots are 10 minutes", "earlier": [SLOTS]},
            "sentences": [
                {"sentence": slot(&made, 0), "text": QUEUE, "speaker": "person",
                 "proof": "proven", "said_at": "2026-03-02T09:01:00Z", "tool": "codex",
                 "ticked": true},
                {"sentence": slot(&made, 1), "text": FIFTEEN, "speaker": "person",
                 "proof": "noted", "said_at": null, "tool": null, "ticked": true},
                {"sentence": slot(&next, 2), "text": "[copy of an answer in codex/0000] Ten.",
                 "speaker": "person", "proof": "noted", "said_at": null, "tool": null,
                 "ticked": false, "blocked": "names_other_conversation"}],
            "not_readable": 0, "refusals": []})
    );
    assert_eq!(
        before,
        (shop.rows(shop.person).await?, shop.rows(shop.group).await?),
        "a preview writes nothing"
    );

    let old = shop.share(&first, &[]).await?;
    assert_eq!(
        old["refusals"],
        json!([{"code": "head_moved", "head": decision,
                "statement": "Pickup slots are 10 minutes"}])
    );
    let missing = shop
        .call(
            SHARE,
            json!({"action": "share", "decision": decision, "to": shop.group.into_inner()}),
        )
        .await;
    assert!(missing.is_err(), "give is required: {missing:?}");
    assert_eq!(shop.rows(shop.person).await?, before.0);

    shop.share(&decision, &[&slot(&made, 0)]).await?;
    let sheet = shop.preview(&decision).await?;
    assert_eq!(sheet["shared"], true);
    let ticks: Vec<_> = sheet["sentences"]
        .as_array()
        .unwrap()
        .iter()
        .map(|sentence| sentence["ticked"].as_bool().unwrap())
        .collect();
    assert_eq!(ticks, [true, false, false]);
    // A second share says exactly what the group has from now on, and a lost
    // reply is answered with the same state.
    let other = shop.share(&decision, &[&slot(&made, 1)]).await?;
    assert_eq!(
        other,
        json!({"shared": true, "changed": true, "given": 1, "withheld": 2})
    );
    assert_eq!(texts(&shop.colleague_why(&decision).await?), [FIFTEEN]);
    let again = shop.share(&decision, &[&slot(&made, 1)]).await?;
    assert_eq!(again["changed"], false);

    // Who has nothing to do with a decision learns nothing about it.
    let note = shop.env.remember("A note").await?;
    for (memory, code) in [
        (note, "not_a_decision"),
        (Uuid::now_v7().to_string(), "not_yours"),
    ] {
        assert_eq!(refused(&shop.preview(&memory).await?), [code]);
        assert_eq!(refused(&shop.share(&memory, &[]).await?), [code]);
    }
    let elsewhere = shop
        .call(
            SHARE,
            json!({"action": "share", "decision": decision, "give": [], "to": Uuid::now_v7()}),
        )
        .await?;
    assert_eq!(refused(&elsewhere), ["already_in_another_group"]);
    shop.env.shutdown().await;
    Ok(())
}

/// `Proxiima.Decisions.join`: a private correction becomes the next version
/// of the group's decision, and nothing of it before.
#[tokio::test]
async fn share_of_a_correction_leaves_one_series() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_correction").await?;
    let (made, _) = shop.slots().await?;
    let decision = handle_of(&made)?;
    shop.share(&decision, &[&slot(&made, 0)]).await?;
    let group = |shop: &Shop| {
        let decision = decision.clone();
        let (person, theirs) = (shop.colleague, shop.theirs.clone());
        (decision, person, theirs)
    };
    let (_, reader, theirs) = group(&shop);
    let look = async |shop: &Shop| -> TestResult<(Value, String, String, String)> {
        Ok((
            shop.colleague_why(&decision).await?,
            shop.rows(shop.group).await?,
            shop.export(shop.group).await?.replace("exported_at", ""),
            shop.rows_under_policies(&theirs).await?,
        ))
    };
    let before = look(&shop).await?;

    let ours = shop
        .correct(
            &decision,
            "Pickup slots are 20 minutes",
            "Fifteen is too tight.",
        )
        .await?;
    let private = handle_of(&ours)?;
    let after = look(&shop).await?;
    assert_eq!(
        (&before.0, &before.1, &before.3),
        (&after.0, &after.1, &after.3),
        "a correction changes nothing the group reads"
    );
    assert!(!after.2.contains("20 minutes"), "{}", after.2);
    let sheet = shop.call(PREVIEW, json!({"decision": private})).await?;
    assert_eq!(sheet["can_share"], true, "{sheet}");
    assert_eq!(
        sheet["corrects"],
        json!({"handle": decision, "statement": SLOTS})
    );
    assert_eq!(sheet["to"]["owner"], json!(shop.group.into_inner()));
    // What the group was denied before is not ticked again by itself.
    let ticks: Vec<_> = sheet["sentences"]
        .as_array()
        .unwrap()
        .iter()
        .map(|sentence| (sentence["text"].as_str().unwrap(), &sentence["ticked"]))
        .collect();
    assert_eq!(
        ticks,
        [
            (QUEUE, &json!(true)),
            (FIFTEEN, &json!(false)),
            ("Fifteen is too tight.", &json!(true)),
        ]
    );

    let share = json!({"action": "share", "to": shop.group.into_inner(), "decision": private,
                       "give": [slot(&made, 0), slot(&ours, 2)]});
    let done = shop.call(SHARE, share.clone()).await?;
    assert_eq!(done["was"], private, "{done}");
    assert_eq!((&done["given"], &done["withheld"]), (&json!(2), &json!(1)));
    let joined = handle_of(&done)?;
    let why = shop.colleague_why(&joined).await?;
    assert_eq!(texts(&why), [QUEUE, "Fifteen is too tight."]);
    assert_eq!(why["sentences"]["not_readable"], 1);
    assert_eq!(why["replaced"]["handle"], decision);
    assert_eq!(why["replaced"]["statement"], SLOTS);
    // The version that was there keeps its own sentences.
    assert_eq!(texts(&shop.colleague_why(&decision).await?), [QUEUE]);

    assert!(shop.why(&private).await.is_err(), "the private one is gone");
    assert_eq!(
        shop.count("SELECT count(DISTINCT handle) FROM proxiima_core.memory m JOIN proxiima_core.decision_v1 d USING (t)")
            .await?,
        1,
        "one decision is left"
    );
    assert_eq!(
        shop.count(super::decisions::ORIGINALS).await?,
        3,
        "each sentence keeps its one original"
    );
    let mine = shop.why(&joined).await?;
    assert_eq!(texts(&mine), [QUEUE, FIFTEEN, "Fifteen is too tight."]);
    assert_eq!(mine["sentences"]["items"][2]["conversation"], CONVERSATION);
    assert_eq!(mine["sentences"]["items"][1]["given"], false);
    assert_eq!(
        shop.found((reader, &theirs), "too tight").await?,
        [joined.as_str()]
    );

    // The reply was lost: the same call answers the same version.
    let again = shop.call(SHARE, share).await?;
    assert_eq!(again["handle"], joined, "{again}");
    assert_eq!(again["changed"], false);

    // A sentence of the joined version is taken back from it.
    shop.take_back(&joined, &slot(&ours, 2)).await?;
    assert!(!shop.rows(shop.group).await?.contains("tight"));
    shop.env.shutdown().await;
    Ok(())
}

/// Every row of `Proxiima.Decisions.join`.
#[tokio::test]
async fn share_of_a_correction_matches_ledger_vectors() -> TestResult {
    let shop = Shop::new("proxiima_share_join").await?;
    let vectors: Value =
        serde_json::from_str(include_str!("../../../../core/tests/ledger_vectors.json"))?;
    let cases = vectors["Proxiima.Decisions.join"].as_array().unwrap();
    assert_eq!(cases.len(), 4);
    for row in cases {
        let case = row["in"][0].as_str().unwrap();
        let made = shop.call(DECIDE, json!({"statement": case})).await?;
        let decision = handle_of(&made)?;
        shop.share(&decision, &[]).await?;
        let mine = shop.correct(&decision, "Mine", "Because of me.").await?;
        let theirs = shop
            .colleague_calls(
                DECIDE,
                json!({"statement": "Theirs", "supersedes": decision}),
            )
            .await?;
        let mut newest = json!(decision);
        if matches!(case, "namedInOver" | "unseen") {
            let first = shop
                .colleague_calls(
                    SHARE,
                    json!({"action": "share", "to": shop.group.into_inner(),
                           "decision": theirs["handle"], "give": []}),
                )
                .await?;
            newest = first["handle"].clone();
        }
        let mut look = json!({"decision": mine["handle"], "give": []});
        let mut share = json!({"action": "share", "to": shop.group.into_inner(),
                               "decision": mine["handle"], "give": []});
        match case {
            "corrected" | "unseen" => {}
            "namedInOver" => {
                share["over"] = newest.clone();
                look["over"] = newest.clone();
            }
            "none" => {
                shop.colleague_calls("core_forget", json!({"memory": decision}))
                    .await?;
            }
            other => panic!("unknown head {other}"),
        }
        let before = shop.rows(shop.person).await?;
        let sheet = shop.call(PREVIEW, look).await?;
        let answer = shop.call(SHARE, share).await?;
        assert_eq!(sheet["can_share"], answer["shared"], "{case}: {sheet}");
        assert_eq!(refused(&sheet), refused(&answer), "{case}");
        let did = match answer["refusals"][0]["code"].as_str() {
            None => {
                let why = shop
                    .colleague_why(answer["handle"].as_str().unwrap())
                    .await?;
                assert_eq!(why["replaced"]["handle"], newest, "{case}: {why}");
                "appendVersion"
            }
            Some("head_moved") => {
                assert_eq!(
                    answer["refusals"],
                    json!([{"code": "head_moved", "head": newest, "statement": "Theirs"}])
                );
                "refuseMovedHead"
            }
            Some("corrected_gone") => "refuseNothingToCorrect",
            Some(other) => panic!("{case}: {other}"),
        };
        assert_eq!(row["out"], did, "{case}: {answer}");
        if did != "appendVersion" {
            assert_eq!(shop.rows(shop.person).await?, before, "{case}");
        }
    }
    shop.env.shutdown().await;
    Ok(())
}

/// Two shares of one correction at once make one version.
#[tokio::test]
async fn share_of_a_correction_twice_at_once_joins_once() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_race").await?;
    let made = shop.call(DECIDE, json!({"statement": "Red"})).await?;
    let decision = handle_of(&made)?;
    shop.share(&decision, &[]).await?;
    let ours = shop.correct(&decision, "Blue", "Blue it is.").await?;
    let share = json!({"action": "share", "to": shop.group.into_inner(), "decision": ours["handle"],
                       "give": [slot(&ours, 0)]});
    let (one, two) = tokio::join!(shop.call(SHARE, share.clone()), shop.call(SHARE, share));
    let (one, two) = (one?, two?);
    assert_eq!(one["handle"], two["handle"], "{one} {two}");
    assert_ne!(one["changed"], two["changed"], "{one} {two}");
    assert_eq!(
        shop.count("SELECT count(*) FROM proxiima_core.decision_v1")
            .await?,
        2
    );
    shop.env.shutdown().await;
    Ok(())
}

/// Between the preview and the share an admin moves the corrected decision to
/// another group of the person. The correction goes to neither: the person was
/// shown the first one, and a share names its group.
#[tokio::test]
async fn share_of_a_correction_goes_to_no_group_the_person_was_not_shown() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_unshown").await?;
    let other = OwnerId::from(proxiima_core::GroupId::new(Uuid::now_v7()));
    shop.env
        .stored_in(shop.colleague, other, Role::admin())
        .await?;
    shop.env
        .store_relation(shop.person, other, Relation::Editor)
        .await?;
    let made = shop.call(DECIDE, json!({"statement": SLOTS})).await?;
    let decision = handle_of(&made)?;
    shop.share(&decision, &[]).await?;
    let ours = shop.correct(&decision, "Mine", "Because of me.").await?;
    let private = handle_of(&ours)?;
    let me = space_authz(shop.person, vec![shop.group, other], Role::editor());
    let ask = async |args: Value| shop.env.call_as_member(shop.person, &me, SHARE, args).await;
    let preview = async || {
        let look = json!({"decision": private});
        shop.env
            .call_as_member(shop.person, &me, PREVIEW, look)
            .await
    };
    let shown = preview().await?;
    assert_eq!(shown["to"]["owner"], json!(shop.group.into_inner()));
    let both = space_authz(shop.colleague, vec![shop.group, other], Role::admin());
    let args = json!({"action": "transfer_to_owner", "entity": decision,
                      "to_owner": other.into_inner()});
    shop.env
        .call_as_member(shop.colleague, &both, "core_transfer", args)
        .await?;

    let before = (shop.rows(shop.person).await?, shop.rows(other).await?);
    let mut share = json!({"action": "share", "decision": private, "give": [slot(&ours, 0)]});
    let unnamed = ask(share.clone()).await;
    assert!(unnamed.is_err(), "a share names its group: {unnamed:?}");
    share["to"] = shown["to"]["owner"].clone();
    let answer = ask(share.clone()).await?;
    assert_eq!(refused(&answer), ["already_in_another_group"], "{answer}");
    let after = (shop.rows(shop.person).await?, shop.rows(other).await?);
    assert_eq!(before, after);

    // Shown where the decision is now, the person shares there.
    share["to"] = preview().await?["to"]["owner"].clone();
    assert_eq!(share["to"], json!(other.into_inner()));
    assert_eq!(ask(share).await?["given"], 1);
    shop.env.shutdown().await;
    Ok(())
}

/// A sign-in that expired is told so by every action, and changes nothing.
#[tokio::test]
async fn share_after_the_sign_in_expired_is_forbidden() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_expired").await?;
    let (made, _) = shop.slots().await?;
    let decision = handle_of(&made)?;
    let said = slot(&made, 0);
    shop.share(&decision, &[&said]).await?;
    let expired = super::verified(
        AuthzContext::for_subject_with_role(
            shop.person.as_user(),
            [(shop.group, Role::editor())],
            AuthPath::HostBearer,
        )
        .with_expires_at(Some(std::time::UNIX_EPOCH)),
    );
    let before = shop.rows(shop.group).await?;
    for (tool, args) in [
        (PREVIEW, json!({"decision": decision})),
        (
            SHARE,
            json!({"action": "share", "to": shop.group.into_inner(), "decision": decision, "give": []}),
        ),
        (
            SHARE,
            json!({"action": "give", "decision": decision, "sentence": slot(&made, 1)}),
        ),
        (SHARE, json!({"action": "take_back", "sentence": said})),
    ] {
        let answer = shop
            .env
            .call_as_member(shop.person, &expired, tool, args.clone())
            .await;
        let told = answer.expect_err("an expired sign-in").to_string();
        assert!(told.contains("Forbidden"), "{tool} {args}: {told}");
    }
    assert_eq!(shop.rows(shop.group).await?, before);
    shop.env.shutdown().await;
    Ok(())
}

/// `Proxiima.Decisions.the_sayers_take_back_is_never_refused` for a person
/// whose session reads nothing of the decision any more.
#[tokio::test]
async fn share_take_back_is_answered_wherever_the_decision_is() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_take_back").await?;
    HELD.lock().unwrap().push(shop.colleague);
    let alone = space_authz(shop.person, vec![], Role::viewer());
    for case in ["left", "moved", "forgotten", "erased"] {
        let made = shop
            .call(
                DECIDE,
                json!({"statement": case,
                       "rests_on": [{"said": FIFTEEN, "speaker": "person"}]}),
            )
            .await?;
        let (decision, sentence) = (handle_of(&made)?, slot(&made, 0));
        shop.share(&decision, &[&sentence]).await?;
        assert!(shop.rows(shop.group).await?.contains(FIFTEEN), "{case}");
        match case {
            "left" => {}
            "moved" => {
                shop.env
                    .engine()
                    .move_group_to_personal(&shop.theirs, shop.group.as_group())
                    .await?;
                assert!(shop.rows(shop.colleague).await?.contains(FIFTEEN));
            }
            "forgotten" => {
                shop.colleague_calls("core_forget", json!({"memory": decision}))
                    .await?;
            }
            "erased" => {
                // Only a group without members is erased.
                shop.env.revoke(&shop.me).await?;
                shop.env.revoke(&shop.theirs).await?;
                let outcome = shop
                    .env
                    .engine()
                    .erase_group_owner(&shop.env.system(), shop.group.as_group())
                    .await?;
                assert!(
                    matches!(outcome, proxiima::OwnerEraseOutcome::Completed { .. }),
                    "{outcome:?}"
                );
            }
            other => panic!("{other}"),
        }
        let take = json!({"action": "take_back", "decision": decision, "sentence": sentence});
        let answer = shop
            .env
            .call_as_member(shop.person, &alone, SHARE, take.clone())
            .await?;
        assert_eq!(
            answer,
            json!({"given": false, "changed": case != "erased"}),
            "{case}"
        );
        for holder in [shop.group, shop.colleague] {
            assert!(!shop.rows(holder).await?.contains(FIFTEEN), "{case}");
        }
        let again = shop
            .env
            .call_as_member(shop.person, &alone, SHARE, take)
            .await?;
        assert_eq!(again, json!({"given": false, "changed": false}), "{case}");
    }
    // Somebody else's sentence is answered alike, and stays.
    let answer = shop
        .colleague_calls(
            SHARE,
            json!({"action": "take_back", "sentence": Uuid::new_v4()}),
        )
        .await?;
    assert_eq!(answer, json!({"given": false, "changed": false}));
    shop.env.shutdown().await;
    Ok(())
}

/// The host keeps a share for the person: nothing is written, the reason is
/// told, the preview knows it before, and a take back is not asked.
#[tokio::test]
async fn share_held_by_the_host_writes_nothing() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_held").await?;
    let (made, _) = shop.slots().await?;
    let decision = handle_of(&made)?;
    let (first, second) = (slot(&made, 0), slot(&made, 1));
    HELD.lock().unwrap().push(shop.person);
    let held = json!([{"code": "held_for_person", "reason": "the person confirms a share"}]);
    let before = shop.rows(shop.person).await?;
    let sheet = shop.preview(&decision).await?;
    assert_eq!(sheet["refusals"], held, "{sheet}");
    let answer = shop.share(&decision, &[&first]).await?;
    assert_eq!(answer, json!({"shared": false, "refusals": held}));
    assert_eq!(shop.rows(shop.person).await?, before);

    HELD.lock().unwrap().retain(|person| *person != shop.person);
    shop.share(&decision, &[&first]).await?;
    HELD.lock().unwrap().push(shop.person);
    let asked = |person: OwnerId| -> Vec<Vec<Uuid>> {
        ASKED
            .lock()
            .unwrap()
            .iter()
            .filter(|(asked, _)| *asked == person)
            .map(|(_, give)| give.clone())
            .collect()
    };
    let answer = shop.give(&decision, &second).await?;
    assert_eq!(refused(&answer), ["held_for_person"], "{answer}");
    let last = asked(shop.person);
    assert_eq!(last.last().unwrap(), &[second.parse::<Uuid>()?]);
    assert_eq!(shop.take_back(&decision, &first).await?["changed"], true);
    assert_eq!(asked(shop.person), last, "a take back asks nothing");
    shop.env.shutdown().await;
    Ok(())
}

/// A decision a Goal rests on is shared like any other and the Goal keeps it.
/// A private correction in that place is not, because its version would be
/// gone from under the Goal, and the preview says so. It tells nothing of a
/// forgotten Goal.
#[tokio::test]
async fn share_of_a_decision_a_goal_rests_on() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_goal").await?;
    let (made, _) = shop.slots().await?;
    let decision = handle_of(&made)?;
    let target = shop
        .env
        .interpret("The queue is too long", &decision)
        .await?;
    let goal = shop
        .env
        .set_goal(&[&decision], &target, "No queue on the 24th")
        .await?;
    let sheet = shop.preview(&decision).await?;
    assert_eq!(sheet["can_share"], true, "{sheet}");
    assert_eq!(shop.share(&decision, &[]).await?["shared"], true);
    let uri = format!("proxiima://goal/{}", handle_of(&goal)?);
    let read = shop.env.read_as_member(shop.person, &shop.me, &uri).await?;
    assert!(read.to_string().contains(&decision), "{read}");

    let ours = shop
        .correct(&decision, "Pickup slots are 20 minutes", "Too tight.")
        .await?;
    let private = handle_of(&ours)?;
    let goal = shop
        .env
        .set_goal(&[&private], &target, "Twenty it is")
        .await?;
    let before = (shop.rows(shop.person).await?, shop.rows(shop.group).await?);
    let sheet = shop.call(PREVIEW, json!({"decision": private})).await?;
    assert_eq!(refused(&sheet), ["goal_rests_on_it"], "{sheet}");
    let answer = shop
        .call(
            SHARE,
            json!({"action": "share", "to": shop.group.into_inner(),
                   "decision": private, "give": []}),
        )
        .await?;
    assert_eq!(refused(&answer), ["goal_rests_on_it"], "{answer}");
    assert_eq!(
        before,
        (shop.rows(shop.person).await?, shop.rows(shop.group).await?)
    );

    let closed = shop
        .call(
            "core_goal",
            json!({"action": "abandon", "goal": handle_of(&goal)?}),
        )
        .await?;
    shop.call("core_forget", json!({"memory": handle_of(&closed)?}))
        .await?;
    let sheet = shop.call(PREVIEW, json!({"decision": private})).await?;
    assert_eq!(refused(&sheet), Vec::<&str>::new(), "{sheet}");
    assert_eq!(shop.share(&private, &[]).await?["shared"], true);
    shop.env.shutdown().await;
    Ok(())
}

/// A group at its cap takes no decision, and the preview knows it.
#[tokio::test]
async fn share_into_a_full_group_is_refused() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_full").await?;
    let (made, _) = shop.slots().await?;
    let decision = handle_of(&made)?;
    shop.env.set_space_cap(shop.group, 0).await?;
    assert_eq!(refused(&shop.preview(&decision).await?), ["space_full"]);
    let before = shop.rows(shop.person).await?;
    assert_eq!(refused(&shop.share(&decision, &[]).await?), ["space_full"]);
    assert_eq!(shop.rows(shop.person).await?, before);
    shop.env.shutdown().await;
    Ok(())
}

/// The sentences of others fill nobody's version: a colleague adds as many
/// of their own as anybody, and a refusal is about theirs alone.
#[tokio::test]
async fn share_of_a_full_decision_leaves_room_for_a_colleagues_reasons() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_full_decision").await?;
    let eight = |whose: &str| -> Vec<Value> {
        (0..8)
            .map(|at| json!({"said": format!("{whose} reason {at}."), "speaker": "person"}))
            .collect()
    };
    let made = shop
        .call(DECIDE, json!({"statement": SLOTS, "rests_on": eight("My")}))
        .await?;
    let decision = handle_of(&made)?;
    shop.share(&decision, &[&slot(&made, 0)]).await?;

    let theirs = shop
        .colleague_calls(
            DECIDE,
            json!({"statement": "Slots are 20 minutes", "supersedes": decision,
                   "rests_on": eight("Another")}),
        )
        .await?;
    let correction = handle_of(&theirs)?;
    let mut one_more = json!({"statement": "Slots are 25 minutes", "supersedes": correction,
                              "rests_on": [{"said": "One more.", "speaker": "person"}]});
    assert_eq!(
        shop.colleague_calls(DECIDE, one_more.clone()).await?,
        json!({"recorded": false, "refusals": [{"code": "too_many_sentences"}]})
    );
    one_more["drop"] = json!([slot(&theirs, 0)]);
    let theirs = shop.colleague_calls(DECIDE, one_more).await?;
    let why = shop.colleague_why(&handle_of(&theirs)?).await?;
    assert_eq!(why["sentences"]["not_readable"], 7, "{why}");
    assert_eq!(texts(&why).len(), 9, "{why}");
    shop.env.shutdown().await;
    Ok(())
}

/// Let `act` happen between the look of the person's next share and its write.
/// The test runs on more than one thread.
fn meanwhile(person: OwnerId, act: impl Future<Output = TestResult> + Send + 'static) {
    let act = move || {
        tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(act)).unwrap();
    };
    MEANWHILE.lock().unwrap().push((person, Box::new(act)));
}

/// `text` with every id named by the part it plays, every time alike, and
/// every list of ids in one order, so two decisions can be compared. The time
/// of an export is left out.
fn without_ids(text: &str, parts: &[(String, &str)]) -> Vec<String> {
    fn plain(value: &mut Value, parts: &[(String, &str)]) {
        match value {
            Value::String(text) => {
                let name = parts
                    .iter()
                    .find(|(id, _)| id == text)
                    .map(|(_, part)| *part);
                let time = time::OffsetDateTime::parse(
                    text,
                    &time::format_description::well_known::Rfc3339,
                );
                if let Some(name) = name {
                    name.clone_into(text);
                } else if Uuid::parse_str(text).is_ok() {
                    "id".clone_into(text);
                } else if time.is_ok() {
                    "time".clone_into(text);
                }
            }
            Value::Array(items) => {
                for item in items.iter_mut() {
                    plain(item, parts);
                }
                if items.iter().all(Value::is_string) {
                    items.sort_by_key(ToString::to_string);
                }
            }
            Value::Object(fields) => {
                fields.remove("exported_at");
                for item in fields.values_mut() {
                    plain(item, parts);
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }
    let mut lines: Vec<String> = serde_json::Deserializer::from_str(text)
        .into_iter::<Value>()
        .map(|value| {
            let mut value = value.expect("rows and exports are JSON");
            plain(&mut value, parts);
            value.to_string()
        })
        .collect();
    lines.sort_unstable();
    lines
}

/// `Causa.Decisions.a_withheld_sentence_moves_no_number`: the rows and the
/// export of the group are the same wherever the withheld sentence stood, also
/// when it was given before and taken back, and whatever it is: its words, its
/// speaker, its proof, its day and its tool.
#[tokio::test]
async fn share_leaves_no_trace_of_where_a_withheld_sentence_stood() -> TestResult {
    let mut seen: Vec<(String, Vec<String>, Vec<String>)> = Vec::new();
    for (place, taken_back, kind) in [
        (0, false, "noted"),
        (1, false, "noted"),
        (2, false, "noted"),
        (3, false, "noted"),
        (0, true, "noted"),
        (2, true, "noted"),
        (3, false, "noted in another tool"),
        (3, true, "noted in another tool"),
        (1, false, "long and of an agent"),
        (0, false, "proven"),
        (0, true, "proven"),
    ] {
        let shop = Shop::as_editor("proxiima_share_place").await?;
        let between = match kind {
            "noted" => noted("Between us."),
            "noted in another tool" => json!({"said": "Between us.", "speaker": "person",
                                              "conversation_id": "claude-code/99"}),
            "long and of an agent" => json!({"said": "Between us. ".repeat(40).trim(),
                                             "speaker": "agent"}),
            _ => json!({"turn": shop.turn("user", 1, "Between us.").await?,
                        "anchor": "Between"}),
        };
        let mut said = vec![
            json!({"said": "Stay open until 17:00?", "speaker": "agent"}),
            json!({"said": "Yes.", "speaker": "person", "answers": usize::from(place == 0)}),
            json!({"said": "It is cold.", "speaker": "person"}),
        ];
        said.insert(place, between);
        let made = shop
            .call(
                DECIDE,
                json!({"statement": SLOTS, "idempotency_key": "place", "rests_on": said}),
            )
            .await?;
        let decision = handle_of(&made)?;
        let mut slots: Vec<String> = (0..4).map(|at| slot(&made, at)).collect();
        let withheld = slots.remove(place);
        let mut give: Vec<&str> = slots.iter().map(String::as_str).collect();
        if taken_back {
            give.push(&withheld);
        }
        shop.share(&decision, &give).await?;
        if taken_back {
            shop.take_back(&decision, &withheld).await?;
        }
        let why = shop.colleague_why(&decision).await?;
        assert_eq!(
            texts(&why),
            ["Stay open until 17:00?", "Yes.", "It is cold."]
        );
        assert_eq!(why["sentences"]["items"][1]["answers"], 0, "{why}");
        assert!(
            texts(&shop.why(&decision).await?)[place].starts_with("Between us."),
            "the person keeps the whole order"
        );
        let parts: Vec<(String, &str)> = [
            (decision.clone(), "the decision"),
            (withheld, "withheld"),
            (slots[0].clone(), "the question"),
            (slots[1].clone(), "the answer"),
            (slots[2].clone(), "the third"),
            (shop.person.into_inner().to_string(), "the person"),
            (shop.group.into_inner().to_string(), "the group"),
        ]
        .into();
        seen.push((
            format!("{kind} at {place}, taken_back={taken_back}"),
            without_ids(&shop.rows_under_policies(&shop.theirs).await?, &parts),
            without_ids(&shop.export(shop.group).await?, &parts),
        ));
        shop.env.shutdown().await;
    }
    let first = &seen[0];
    assert!(first.1.iter().any(|row| row.contains("It is cold.")));
    assert!(first.2.iter().any(|row| row.contains("It is cold.")));
    for other in &seen[1..] {
        let case = &other.0;
        for (mine, theirs) in [(&first.1, &other.1), (&first.2, &other.2)] {
            let differ: Vec<_> = theirs.iter().filter(|row| !mine.contains(row)).collect();
            assert!(differ.is_empty(), "{case} differs: {differ:#?}");
            assert_eq!(mine.len(), theirs.len(), "{case}");
        }
    }
    Ok(())
}

/// Sentences given one after the other stand in the order said, for the
/// person and for the group, whoever said them.
#[tokio::test]
async fn share_keeps_the_order_said_however_it_is_given() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_order").await?;
    let said: Vec<Value> = (0..5)
        .map(|at| json!({"said": format!("Reason {at}."), "speaker": "person"}))
        .collect();
    let made = shop
        .call(DECIDE, json!({"statement": SLOTS, "rests_on": said}))
        .await?;
    let decision = handle_of(&made)?;
    let whole: Vec<String> = (0..5).map(|at| format!("Reason {at}.")).collect();
    shop.share(&decision, &[&slot(&made, 3)]).await?;
    let mut has = vec![3];
    for at in [1, 4, 0, 2] {
        shop.give(&decision, &slot(&made, at)).await?;
        has.push(at);
        has.sort_unstable();
        let expected: Vec<&str> = has.iter().map(|at| whole[*at].as_str()).collect();
        assert_eq!(texts(&shop.colleague_why(&decision).await?), expected);
        assert_eq!(texts(&shop.why(&decision).await?), whole);
    }
    let theirs = shop
        .colleague_calls(
            DECIDE,
            json!({"statement": "Slots are 20 minutes", "supersedes": decision,
                   "rests_on": [{"said": "Another reason.", "speaker": "person"}]}),
        )
        .await?;
    let theirs = handle_of(&theirs)?;
    let sheet = shop
        .colleague_calls(PREVIEW, json!({"decision": theirs}))
        .await?;
    let done = shop
        .colleague_calls(
            SHARE,
            json!({"action": "share", "to": shop.group.into_inner(), "decision": theirs,
                   "give": [sheet["sentences"][5]["sentence"]]}),
        )
        .await?;
    let why = shop.why(done["handle"].as_str().unwrap()).await?;
    assert_eq!(texts(&why)[..5], whole);
    assert_eq!(texts(&why)[5], "Another reason.");
    shop.env.shutdown().await;
    Ok(())
}

/// A sentence as the person or an agent wrote it down.
fn noted(words: &str) -> Value {
    json!({"said": words, "speaker": "person"})
}

/// The last sentence a decision write made.
fn last(made: &Value) -> String {
    slot(
        made,
        made["sentences"].as_array().map_or(0, |all| all.len() - 1),
    )
}

/// A private correction waits while the group gets sentences that were said
/// before. Its own sentences stay behind them, for its writer and for the
/// group it joins.
#[tokio::test]
async fn share_of_a_correction_that_waited_keeps_the_order_said() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_waited").await?;
    let base = ["One.", "Two.", "Three.", "Four."];
    for by_colleague in [false, true] {
        let call = async |tool: &str, args: Value| {
            if by_colleague {
                shop.colleague_calls(tool, args).await
            } else {
                shop.call(tool, args).await
            }
        };
        let made = shop
            .call(
                DECIDE,
                json!({"statement": format!("Base {by_colleague}"), "rests_on": base.map(noted)}),
            )
            .await?;
        let decision = handle_of(&made)?;
        shop.share(&decision, &[&slot(&made, 3)]).await?;
        let first = call(
            DECIDE,
            json!({"statement": "Next", "supersedes": decision, "rests_on": [noted("Last.")]}),
        )
        .await?;
        let second = call(
            DECIDE,
            json!({"statement": "Next again", "supersedes": first["handle"],
                   "rests_on": [noted("Very last.")]}),
        )
        .await?;
        let private = handle_of(&second)?;
        for at in 0..3 {
            shop.give(&decision, &slot(&made, at)).await?;
        }
        let whole = ["One.", "Two.", "Three.", "Four.", "Last.", "Very last."];
        let alone = if by_colleague {
            shop.colleague_why(&private).await?
        } else {
            shop.why(&private).await?
        };
        assert_eq!(texts(&alone), whole, "private, by_colleague={by_colleague}");
        let mut give = vec![last(&first), last(&second)];
        if !by_colleague {
            give.extend((0..4).map(|at| slot(&made, at)));
        }
        let share = json!({"action": "share", "to": shop.group.into_inner(),
                           "decision": private, "give": give});
        let joined = handle_of(&call(SHARE, share).await?)?;
        assert_eq!(
            texts(&shop.colleague_why(&joined).await?),
            whole,
            "joined, by_colleague={by_colleague}"
        );
    }
    shop.env.shutdown().await;
    Ok(())
}

/// A decision whose noted sentences "One." and "Two." come after `before`. Each
/// was noted in a conversation of its own.
async fn noted_against_the_slots(shop: &Shop, before: &[Value]) -> TestResult<Value> {
    let noted = |words: &str, conversation: &str| json!({"said": words, "speaker": "person", "conversation_id": conversation});
    let two = [noted("One.", "codex/one"), noted("Two.", "codex/two")];
    against_the_slots(shop, &[before, &two].concat()).await
}

/// A decision whose last two sentences have slots in the other order, so
/// nothing but what is stored tells it.
async fn against_the_slots(shop: &Shop, rests_on: &[Value]) -> TestResult<Value> {
    let at = rests_on.len() - 2;
    loop {
        let decide = json!({"statement": format!("Base {}", Uuid::new_v4()), "rests_on": rests_on});
        let made = shop.call(DECIDE, decide).await?;
        if slot(&made, at) > slot(&made, at + 1) {
            return Ok(made);
        }
    }
}

/// The key of a decision was made from every sentence it rests on, also from
/// those the group does not get. It stays behind when the decision goes, and a
/// correction that joins gets one that is made from its private id alone.
#[tokio::test]
async fn share_brings_no_request_key_into_the_group() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_keys").await?;
    let keys = async |owner: OwnerId| -> TestResult<Vec<String>> {
        let admin = shop.env.admin().await?;
        let keys = sqlx::query_scalar(
            "SELECT k.ingest_key FROM proxiima_core.ingest_keys k
               JOIN proxiima_core.decision_v1 d USING (t) WHERE k.owner_id = $1",
        )
        .bind(owner.into_inner())
        .fetch_all(&admin)
        .await?;
        admin.close().await;
        Ok(keys)
    };
    let decide = |statement: &str, supersedes: Option<&str>| {
        let mut args = json!({"statement": statement, "idempotency_key": statement,
                              "rests_on": [noted("Ticked."), noted("Not ticked.")]});
        if let Some(supersedes) = supersedes {
            args["supersedes"] = json!(supersedes);
        }
        args
    };
    let made = shop.call(DECIDE, decide("Base", None)).await?;
    let decision = handle_of(&made)?;
    let mut private = keys(shop.person).await?;
    assert_eq!(private.len(), 2, "the key and its fingerprint");
    shop.share(&decision, &[&slot(&made, 0)]).await?;
    assert_eq!(keys(shop.group).await?, [] as [String; 0]);

    let ours = shop.call(DECIDE, decide("Again", Some(&decision))).await?;
    let correction = handle_of(&ours)?;
    private.extend(keys(shop.person).await?);
    assert_eq!(private.len(), 4);
    let share = json!({"action": "share", "to": shop.group.into_inner(),
                       "decision": correction, "give": [last(&ours)]});
    assert_eq!(shop.call(SHARE, share).await?["shared"], true);
    let expected = [proxiima_core::RequestKey::new(
        proxiima_core::KeyScope::Decision,
        proxiima_core::IdempotencyKey::new(format!("share:{correction}"))?,
        proxiima_core::ContentFingerprint::builder(proxiima_core::KeyScope::Decision)
            .uuid_set("share", [Uuid::parse_str(&correction)?])
            .build(),
    )]
    .map(|key| [key.request_row_key(), key.fingerprint_row_key()])
    .concat();
    let mut theirs = keys(shop.group).await?;
    theirs.sort_unstable_by(|one, other| other.cmp(one));
    assert_eq!(theirs, expected);
    let export = shop.export(shop.group).await?;
    assert!(export.contains(&expected[0]));
    for key in private {
        assert!(!export.contains(&key), "{key}");
    }
    shop.env.shutdown().await;
    Ok(())
}

/// Later versions quote one stored turn again. Each quote stands where the turn
/// has it, for the person and for the group
/// (`Causa.Decisions.a_turn_reads_in_its_own_order`).
#[tokio::test]
async fn share_of_more_quotes_from_one_turn_keeps_its_order() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_one_turn").await?;
    let whole = [
        "Alpha comes first.",
        "Beta comes second.",
        "Gamma comes third.",
        "Delta comes last.",
    ];
    let turn = shop.turn("user", 1, &whole.join(" ")).await?;
    for versions in [vec![0..2, 2..3, 3..4], vec![3..4, 0..1, 1..3]] {
        let mut head: Option<String> = None;
        let mut quoted: Vec<usize> = Vec::new();
        for version in versions {
            quoted.extend(version.clone());
            quoted.sort_unstable();
            let rests_on: Vec<Value> = version
                .map(|at| json!({"turn": turn, "anchor": whole[at]}))
                .collect();
            let mut decide = json!({"statement": "Greek", "rests_on": rests_on});
            if let Some(head) = &head {
                decide["supersedes"] = json!(head);
            }
            let made = shop.call(DECIDE, decide).await?;
            let decision = handle_of(&made)?;
            let expected: Vec<&str> = quoted.iter().map(|at| whole[*at]).collect();
            assert_eq!(texts(&shop.why(&decision).await?), expected);
            let give: Vec<String> = (0..quoted.len()).map(|at| slot(&made, at)).collect();
            let share = json!({"action": "share", "to": shop.group.into_inner(),
                               "decision": decision, "give": give});
            let shared = shop.call(SHARE, share).await?;
            assert_eq!(shared["shared"], true, "{shared}");
            let joined = shared["handle"].as_str().map_or(decision, str::to_owned);
            assert_eq!(texts(&shop.colleague_why(&joined).await?), expected);
            head = Some(joined);
        }
    }
    shop.env.shutdown().await;
    Ok(())
}

/// The person deletes the conversation of a given sentence and leaves the
/// group its words. It stays before the one it was noted before, also when a
/// sentence said earlier is given after that.
#[tokio::test]
async fn share_keeps_the_order_said_when_one_original_is_gone() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_one_gone").await?;
    let turn = shop.turn("user", 1, "Said long before.").await?;
    let before = json!({"turn": turn, "anchor": "long before"});
    let made = noted_against_the_slots(&shop, &[before]).await?;
    let decision = handle_of(&made)?;
    shop.share(&decision, &[&slot(&made, 1), &slot(&made, 2)])
        .await?;
    shop.erase(shop.person, conversation("codex/one"), DELETED)
        .await?;
    assert_eq!(texts(&shop.why(&decision).await?)[0], "Said long before.");
    assert_eq!(
        texts(&shop.colleague_why(&decision).await?),
        ["One.", "Two."]
    );
    shop.give(&decision, &slot(&made, 0)).await?;
    assert_eq!(
        texts(&shop.colleague_why(&decision).await?),
        ["Said long before.", "One.", "Two."]
    );
    assert_eq!(shop.count(STALE).await?, 0);
    shop.env.shutdown().await;
    Ok(())
}

/// Two sentences of one moment, and a deletion of one that leaves its words
/// with the group. What the person and the group read stays in the order it had
/// before, whether the other one was given earlier or is given after that
/// (`Proxiima.Decisions.keepsPlace`).
#[tokio::test]
async fn share_beside_a_deletion_turns_no_two_sentences_round() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_pairs").await?;
    let turn = async |talk: &str, speaker: &str, text: &str| -> TestResult<String> {
        let turn = json!({"conversation_id": talk, "speaker": speaker, "text": text,
                          "observed_at": "2026-03-02T09:00:00Z", "idempotency_key": text});
        handle_of(&shop.call("core_record_utterance", turn).await?)
    };
    let question = "Here is what I found. Shall we close at noon?";
    let question = turn("codex/asked", "agent", question).await?;
    let answer = turn("codex/asked", "user", "Yes.").await?;
    let late = "It was cold and the oven was slow. This one stands late.";
    let late = turn("codex/late", "user", late).await?;
    let early = turn("codex/early", "user", "This one stands early.").await?;
    let answered = [
        json!({"turn": question, "anchor": "at noon"}),
        json!({"turn": answer, "anchor": "Yes", "answers": 0}),
    ];
    let one_time = [
        json!({"turn": late, "anchor": "stands late"}),
        json!({"turn": early, "anchor": "stands early"}),
    ];
    let one_call = [
        json!({"said": "One.", "speaker": "person", "conversation_id": "codex/one"}),
        json!({"said": "Two.", "speaker": "person", "conversation_id": "codex/two"}),
    ];
    let the_answer = SeriesSelection::Ids(vec![memory(&answer)]);
    let mut decisions = Vec::new();
    for (case, rests_on, gone, given) in [
        (
            "noted, two given late",
            &one_call,
            conversation("codex/one"),
            1,
        ),
        ("noted, both given", &one_call, conversation("codex/one"), 2),
        ("question and answer", &answered, the_answer, 2),
        (
            "two turns of one time",
            &one_time,
            conversation("codex/late"),
            2,
        ),
    ] {
        let made = against_the_slots(&shop, rests_on).await?;
        let decision = handle_of(&made)?;
        let order: Vec<String> = texts(&shop.why(&decision).await?)
            .into_iter()
            .map(str::to_owned)
            .collect();
        let slots = [slot(&made, 0), slot(&made, 1)];
        let give: Vec<&str> = slots[..given].iter().map(String::as_str).collect();
        assert_eq!(shop.share(&decision, &give).await?["shared"], true);
        decisions.push((case, decision, order, slots, given, gone));
    }
    for (.., gone) in &decisions {
        shop.erase(shop.person, gone.clone(), DELETED).await?;
    }
    for (case, decision, order, slots, given, _) in &decisions {
        assert_eq!(&texts(&shop.why(decision).await?), order, "{case}");
        if *given == 1 {
            let late = shop.give(decision, &slots[1]).await?;
            assert_eq!(late["given"], true, "{case}: {late}");
        }
        let theirs = shop.colleague_why(decision).await?;
        assert_eq!(&texts(&theirs), order, "{case}, the group");
    }
    assert_eq!(shop.count(STALE).await?, 0);
    shop.env.shutdown().await;
    Ok(())
}

/// The sentences of two people alternate in time and stand in two versions.
/// Both and a third member read one order, and each finds the sentence they
/// kept back at its place alone. The numbers of the group count over both
/// versions, before and after a deletion that leaves the words.
#[tokio::test]
async fn share_reads_in_one_order_for_every_member() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_one_order").await?;
    let member = someone();
    let reads = shop
        .env
        .stored_in(member, shop.group, Role::viewer())
        .await?;
    let mut head: Option<String> = None;
    for (by_colleague, said) in [
        (
            false,
            [(1, "Alpha."), (2, "Kept."), (5, "Charlie."), (7, "Echo.")],
        ),
        (
            true,
            [(3, "Bravo."), (4, "Held."), (6, "Delta."), (0, "Zero.")],
        ),
    ] {
        let call = async |tool: &str, args: Value| {
            if by_colleague {
                shop.colleague_calls(tool, args).await
            } else {
                shop.call(tool, args).await
            }
        };
        let mut rests_on = Vec::new();
        for (minute, text) in said {
            let turn = json!({"conversation_id": format!("codex/{minute}"), "speaker": "user",
                              "text": text, "observed_at": format!("2026-03-02T09:0{minute}:00Z"),
                              "idempotency_key": text});
            let turn = handle_of(&call("core_record_utterance", turn).await?)?;
            rests_on.push(json!({"turn": turn, "anchor": text.trim_end_matches('.')}));
        }
        let decide = json!({"statement": format!("By {by_colleague}"), "supersedes": head,
                            "rests_on": rests_on});
        let made = call(DECIDE, decide).await?;
        let give: Vec<&Value> = made["sentences"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|sentence| said.iter().any(|(_, text)| sentence["text"] == *text))
            .filter(|sentence| sentence["text"] != "Kept." && sentence["text"] != "Held.")
            .map(|sentence| &sentence["sentence"])
            .collect();
        assert_eq!(give.len(), 3, "{made}");
        let share = json!({"action": "share", "to": shop.group.into_inner(),
                           "decision": made["handle"], "give": give});
        let shared = call(SHARE, share).await?;
        assert_eq!(shared["shared"], true, "{shared}");
        let handle = shared["handle"].as_str().map(str::to_owned);
        head = Some(handle.map_or_else(|| handle_of(&made), Ok)?);
    }
    let head = head.ok_or("a decision")?;
    for deleted in [false, true] {
        if deleted {
            let gone = conversation("codex/5");
            shop.erase(shop.person, gone, DELETED).await?;
        }
        let why = format!("proxiima://memory/{head}/why");
        let third = shop.env.read_as_member(member, &reads, &why).await?;
        let given = ["Zero.", "Alpha.", "Bravo.", "Charlie.", "Delta.", "Echo."];
        assert_eq!(texts(&third), given, "deleted: {deleted}");
        let own = |at: usize, text| [&given[..at], &[text], &given[at..]].concat();
        let (mine, theirs) = (shop.why(&head).await?, shop.colleague_why(&head).await?);
        assert_eq!(texts(&mine), own(2, "Kept."), "deleted: {deleted}");
        assert_eq!(texts(&theirs), own(3, "Held."), "deleted: {deleted}");
        let admin = shop.env.admin().await?;
        let numbered: Vec<(i64, String)> = sqlx::query_as(
            "SELECT \"position\", words FROM proxiima_core.decision_sentence
              WHERE owner_id = $1 AND words IS NOT NULL ORDER BY \"position\"",
        )
        .bind(shop.group.into_inner())
        .fetch_all(&admin)
        .await?;
        admin.close().await;
        let counted: Vec<_> = (1..).zip(given.map(str::to_owned)).collect();
        assert_eq!(numbered, counted, "deleted: {deleted}");
    }
    shop.env.shutdown().await;
    Ok(())
}

/// The sayer of a sentence was erased, and the group keeps the words without
/// their place (`Causa.Decisions.a_row_without_a_place_keeps_its_order`). It
/// stays where it stood when another decision comes in from a group that
/// numbered its sentences apart, when a correction adds one, and in the space
/// of a person.
#[tokio::test]
async fn share_keeps_the_order_of_a_sentence_whose_sayer_was_erased() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_sayer_gone").await?;
    // Everything the caller said, for a share takes back what it does not name.
    let share = |made: &Value| {
        let said = made["sentences"].as_array().unwrap().iter();
        let give: Vec<&Value> = said.map(|sentence| &sentence["sentence"]).collect();
        json!({"action": "share", "decision": made["handle"], "give": give,
               "to": shop.group.into_inner()})
    };
    let decide = |head: &Value, words: &str| json!({"statement": words, "supersedes": head, "rests_on": [noted(words)]});
    let first = json!({"statement": "First", "rests_on": [noted("Alpha.")]});
    let first = shop.colleague_calls(DECIDE, first).await?;
    shop.colleague_calls(SHARE, share(&first)).await?;
    let ours = shop
        .call(DECIDE, decide(&first["handle"], "Bravo."))
        .await?;
    let joined = shop.call(SHARE, share(&ours)).await?;
    let theirs = shop
        .colleague_calls(DECIDE, decide(&joined["handle"], "Charlie."))
        .await?;
    let joined = shop.colleague_calls(SHARE, share(&theirs)).await?;
    let decision = handle_of(&joined)?;
    let three = ["Alpha.", "Bravo.", "Charlie."];
    assert_eq!(texts(&shop.colleague_why(&decision).await?), three);

    // A correction with two sentences, held by another group and given there.
    let mut two = decide(&joined["handle"], "Yankee.");
    two["rests_on"] = json!([noted("Yankee."), noted("Zulu.")]);
    let two = shop.colleague_calls(DECIDE, two).await?;
    let apart = handle_of(&two)?;
    let other = OwnerId::from(proxiima_core::GroupId::new(Uuid::now_v7()));
    shop.env
        .stored_in(shop.colleague, other, Role::admin())
        .await?;
    let both = space_authz(shop.colleague, vec![shop.group, other], Role::admin());
    let ask = async |tool: &str, args: Value| {
        shop.env
            .call_as_member(shop.colleague, &both, tool, args)
            .await
    };
    let move_to = |to: OwnerId| json!({"action": "transfer_to_owner", "entity": apart, "to_owner": to.into_inner()});
    ask("core_transfer", move_to(other)).await?;
    // Behind the colleague's own Alpha and Charlie.
    for at in [2, 3] {
        let give = json!({"action": "give", "decision": apart, "sentence": slot(&two, at)});
        assert_eq!(ask(SHARE, give).await?["given"], true);
    }

    let (system, person) = (shop.env.system(), shop.person.as_user());
    shop.env
        .engine()
        .erase_personal_owner(&system, person, "decision-drop".into())
        .await?;
    assert_eq!(texts(&shop.colleague_why(&decision).await?), three);
    ask("core_transfer", move_to(shop.group)).await?;
    assert_eq!(texts(&shop.colleague_why(&decision).await?), three);
    let five = [&three[..], &["Yankee.", "Zulu."]].concat();
    assert_eq!(texts(&shop.colleague_why(&apart).await?), five);

    let next = shop
        .colleague_calls(DECIDE, decide(&joined["handle"], "Delta."))
        .await?;
    let joined = shop.colleague_calls(SHARE, share(&next)).await?;
    let four = [&three[..], &["Delta."]].concat();
    let decision = handle_of(&joined)?;
    assert_eq!(texts(&shop.colleague_why(&decision).await?), four);

    // In a person's space, whose own decisions count from 1 in each version.
    shop.env
        .engine()
        .move_group_to_personal(&shop.theirs, shop.group.as_group())
        .await?;
    let mut two = decide(&joined["handle"], "Echo.");
    two["rests_on"] = json!([noted("Echo."), noted("Foxtrot.")]);
    let last = handle_of(&shop.colleague_calls(DECIDE, two).await?)?;
    let six = [&four[..], &["Echo.", "Foxtrot."]].concat();
    assert_eq!(texts(&shop.colleague_why(&last).await?), six);
    assert_eq!(shop.count(STALE).await?, 0);
    shop.env.shutdown().await;
    Ok(())
}

/// Two groups number the sentences of one decision apart. When the sayer of
/// one is erased, a member of both reads the sentences of each group in the
/// order they had: a number of the other group says nothing about it.
#[tokio::test]
async fn share_held_by_two_groups_keeps_the_order_of_each() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_two_groups").await?;
    let other = OwnerId::from(proxiima_core::GroupId::new(Uuid::now_v7()));
    shop.env
        .stored_in(shop.colleague, other, Role::admin())
        .await?;
    let both = space_authz(shop.colleague, vec![shop.group, other], Role::admin());
    let turn = |minute: u8, text: &str| {
        json!({"conversation_id": "codex/two", "speaker": "user", "text": text,
               "observed_at": format!("2026-03-02T09:0{minute}:00Z"), "idempotency_key": text})
    };
    let theirs = async |tool: &str, args: Value| {
        shop.env
            .call_as_member(shop.colleague, &both, tool, args)
            .await
    };
    let quote = async |minute, text| -> TestResult<Value> {
        let made = theirs("core_record_utterance", turn(minute, text)).await?;
        Ok(json!({"turn": handle_of(&made)?, "anchor": text}))
    };
    let slots = |made: &Value, said: &[&str]| -> Vec<Value> {
        let all = made["sentences"].as_array().unwrap().iter();
        all.filter(|sentence| said.iter().any(|text| sentence["text"] == *text))
            .map(|sentence| sentence["sentence"].clone())
            .collect()
    };

    // The group holds One, Mine and Three, and numbers them 1, 2 and 3.
    let first = json!({"statement": "First",
                       "rests_on": [quote(2, "One").await?, quote(4, "Three").await?]});
    let first = theirs(DECIDE, first).await?;
    let share = json!({"action": "share", "decision": first["handle"],
                       "give": slots(&first, &["One", "Three"]), "to": shop.group.into_inner()});
    assert_eq!(theirs(SHARE, share).await?["given"], 2);
    let mine = shop.call("core_record_utterance", turn(3, "Mine")).await?;
    let mine = json!({"statement": "Second", "supersedes": first["handle"],
                      "rests_on": [{"turn": mine["handle"], "anchor": "Mine"}]});
    let mine = shop.call(DECIDE, mine).await?;
    let share = json!({"action": "share", "to": shop.group.into_inner(), "decision": mine["handle"],
                       "give": slots(&mine, &["Mine"])});
    let joined = shop.call(SHARE, share).await?;

    // The other one holds Early and Late, and numbers them 1 and 2.
    let apart = json!({"statement": "Third", "supersedes": joined["handle"],
                       "rests_on": [quote(1, "Early").await?, quote(5, "Late").await?]});
    let apart = theirs(DECIDE, apart).await?;
    let decision = handle_of(&apart)?;
    let to_other = json!({"action": "transfer_to_owner", "entity": decision,
                          "to_owner": other.into_inner()});
    theirs("core_transfer", to_other).await?;
    for sentence in slots(&apart, &["Early", "Late"]) {
        let give = json!({"action": "give", "decision": decision, "sentence": sentence});
        assert_eq!(theirs(SHARE, give).await?["given"], true);
    }

    let reader = someone();
    for group in [shop.group, other] {
        shop.env.stored_in(reader, group, Role::viewer()).await?;
    }
    let sees = space_authz(reader, vec![shop.group, other], Role::viewer());
    let why = format!("proxiima://memory/{decision}/why");
    let five = ["Early", "One", "Mine", "Three", "Late"];
    assert_eq!(
        texts(&shop.env.read_as_member(reader, &sees, &why).await?),
        five
    );
    let (system, person) = (shop.env.system(), shop.person.as_user());
    shop.env
        .engine()
        .erase_personal_owner(&system, person, "two-groups".into())
        .await?;
    assert_eq!(
        texts(&shop.env.read_as_member(reader, &sees, &why).await?),
        five
    );
    shop.env.shutdown().await;
    Ok(())
}

/// A person deletes a conversation that a shared decision rests on. The read
/// before names the decision, the same deletion takes the sentences back, and
/// the group keeps the one of another conversation, numbered and found by its
/// words alone.
#[tokio::test]
async fn share_is_taken_back_with_its_conversation() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_deletion").await?;
    let turn = shop.turn("user", 1, QUEUE).await?;
    let made = shop
        .call(
            DECIDE,
            json!({"statement": SLOTS, "rests_on": [
                {"turn": turn, "anchor": "forty people"},
                {"said": FIFTEEN, "speaker": "person", "conversation_id": CONVERSATION},
                {"said": "It is cold.", "speaker": "person", "conversation_id": "codex/other"}]}),
        )
        .await?;
    let decision = handle_of(&made)?;
    let slots: Vec<String> = (0..3).map(|at| slot(&made, at)).collect();
    shop.share(&decision, &[&slots[0], &slots[1], &slots[2]])
        .await?;

    let whole = || conversation(CONVERSATION);
    let named = shop.given_words(whole()).await?;
    let [named] = named.as_slice() else {
        panic!("one decision: {named:?}");
    };
    assert_eq!(named.handle, memory(&decision));
    assert_eq!((named.statement.as_str(), named.sentences), (SLOTS, 2));
    assert_eq!(named.held_by, shop.group);
    let early = shop.erase(shop.person, whole(), TAKEN_BACK).await;
    assert_given_words_remain(early, &[&decision]);

    let taken = shop.take_back_words(whole()).await?;
    assert_eq!((taken.sentences, taken.more_remaining), (2, false));
    shop.erase(shop.person, whole(), TAKEN_BACK).await?;
    for gone in ["forty people", FIFTEEN, CONVERSATION] {
        assert_eq!(shop.tables_with(gone).await?, [] as [String; 0], "{gone}");
    }
    assert_eq!(
        texts(&shop.colleague_why(&decision).await?),
        ["It is cold."]
    );
    assert_eq!(
        shop.count("SELECT max(\"position\") FROM proxiima_core.decision_sentence")
            .await?,
        1
    );
    assert_eq!(shop.count(STALE).await?, 0);
    let answer = shop.give(&decision, &slots[1]).await?;
    assert_eq!(refused(&answer), ["sentence_gone"], "{answer}");
    shop.env.shutdown().await;
    Ok(())
}

/// A question the person deleted and left with the group is still theirs to
/// take back, and its answer goes with it.
#[tokio::test]
async fn share_take_back_of_a_deleted_question_takes_its_answer() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_deleted_question").await?;
    let made = shop
        .call(
            DECIDE,
            json!({"statement": "Open until 17:00", "rests_on": [
                {"said": "Stay open until 17:00?", "speaker": "agent",
                 "conversation_id": CONVERSATION},
                {"said": "Yes.", "speaker": "person", "conversation_id": CONVERSATION,
                 "answers": 0}]}),
        )
        .await?;
    let decision = handle_of(&made)?;
    let (question, yes) = (slot(&made, 0), slot(&made, 1));
    shop.share(&decision, &[&question, &yes]).await?;
    shop.erase(shop.person, conversation(CONVERSATION), DELETED)
        .await?;
    assert_eq!(
        texts(&shop.colleague_why(&decision).await?),
        ["Stay open until 17:00?", "Yes."]
    );
    assert_eq!(
        shop.take_back(&decision, &question).await?,
        json!({"given": false, "changed": true, "also": [yes]})
    );
    assert_eq!(
        texts(&shop.colleague_why(&decision).await?),
        [] as [&str; 0]
    );
    assert_eq!(shop.count(NAMES_A_WITHHELD_QUESTION).await?, 0);
    for gone in ["17:00?", "Yes."] {
        assert_eq!(shop.tables_with(gone).await?, [] as [String; 0], "{gone}");
    }
    shop.env.shutdown().await;
    Ok(())
}

/// The three calls of a person, each beside a deletion of the conversation and
/// in both orders. Whoever comes second waits, sees what the first one did and
/// says so, and the deletion ends with no word left.
#[tokio::test]
#[allow(clippy::too_many_lines)] // three calls in two orders
async fn share_and_a_deletion_wait_for_each_other() -> TestResult {
    let whole = || conversation(CONVERSATION);
    for (action, person_first) in [
        ("share", true),
        ("share", false),
        ("give", true),
        ("give", false),
        ("take_back", true),
        ("take_back", false),
    ] {
        let case = format!("{action}, person_first={person_first}");
        let shop = Shop::as_editor("proxiima_share_beside_deletion").await?;
        let (made, _) = shop.slots().await?;
        let decision = handle_of(&made)?;
        let sentence = slot(&made, 1);
        let ticked: &[&str] = if action == "take_back" {
            &[&sentence]
        } else {
            &[]
        };
        if action != "share" {
            shop.share(&decision, ticked).await?;
        }
        let act = async {
            match action {
                "share" => shop.share(&decision, &[&sentence]).await,
                "give" => shop.give(&decision, &sentence).await,
                _ => shop.take_back(&decision, &sentence).await,
            }
        };
        if person_first {
            let page = shop.erase(shop.person, whole(), TAKEN_BACK);
            let (given, page) = Box::pin(shop.one_after_the_other(&decision, act, page)).await?;
            let answer = given?;
            assert_eq!(answer["changed"], true, "{case}: {answer}");
            if action == "take_back" {
                page?;
            } else {
                assert_given_words_remain(page, &[&decision]);
                assert_eq!(texts(&shop.colleague_why(&decision).await?), [FIFTEEN]);
            }
        } else {
            let mut page = shop
                .env
                .engine()
                .system_unit_of_work(shop.env.system_authority())?;
            // Words the group has would refuse a page that wants them back.
            let why = if action == "take_back" {
                DELETED
            } else {
                TAKEN_BACK
            };
            page.erase_conversation_turns(shop.person, whole(), why, EraseMode::Erase)
                .await?;
            let commit = async {
                shop.waiting(1).await;
                page.commit().await
            };
            let (late, committed) = tokio::join!(act, commit);
            committed?;
            let answer = late?;
            if action == "take_back" {
                assert_eq!(answer, json!({"given": false, "changed": true}), "{case}");
            } else {
                assert_eq!(refused(&answer), ["sentence_gone"], "{case}: {answer}");
                assert_eq!(
                    shop.count("SELECT count(words) FROM proxiima_core.decision_sentence")
                        .await?,
                    0,
                    "{case}"
                );
            }
        }
        shop.take_back_words(whole()).await?;
        shop.erase(shop.person, whole(), TAKEN_BACK).await?;
        for gone in ["forty people", FIFTEEN, CONVERSATION] {
            assert_eq!(
                shop.tables_with(gone).await?,
                [] as [String; 0],
                "{case}: {gone}"
            );
        }
        assert_eq!(shop.count(STALE).await?, 0, "{case}");
        assert_eq!(shop.count(DEADLOCKS).await?, 0, "{case}");
        shop.env.shutdown().await;
    }
    Ok(())
}

/// A correction that an admin moved into the group lists the sentences of the
/// decision it corrects. Its forgotten version comes back beside each call that
/// changes what the group has, in both orders. The second one waits, and the
/// text for search has the words the group has in the end.
#[tokio::test]
#[allow(clippy::too_many_lines)] // four calls in two orders
async fn share_beside_a_restore_leaves_no_word_in_search() -> TestResult {
    for (action, restore_first) in [
        ("share", true),
        ("share", false),
        ("give", true),
        ("give", false),
        ("take_back", true),
        ("take_back", false),
        ("the host's take back", true),
        ("the host's take back", false),
    ] {
        let case = format!("{action}, restore_first={restore_first}");
        let shop = Shop::as_editor("proxiima_share_beside_restore").await?;
        let (made, _) = shop.slots().await?;
        let decision = handle_of(&made)?;
        let (first, second) = (slot(&made, 0), slot(&made, 1));
        shop.share(&decision, &[&second]).await?;
        let mut theirs = decision.clone();
        for statement in ["Theirs", "Theirs again"] {
            let next = json!({"statement": statement, "supersedes": theirs});
            theirs = handle_of(&shop.colleague_calls(DECIDE, next).await?)?;
        }
        let moved = json!({"action": "transfer_to_owner", "entity": theirs,
                           "to_owner": shop.group.into_inner()});
        shop.colleague_calls("core_transfer", moved).await?;
        shop.colleague_calls("core_forget", json!({"memory": theirs}))
            .await?;
        let ours = shop.correct(&decision, "Ours", "Too tight.").await?;

        let act = async {
            match action {
                // It names nothing, so the group loses what it had.
                "share" => {
                    let share = json!({"action": "share", "to": shop.group.into_inner(),
                                       "decision": ours["handle"], "give": []});
                    assert_eq!(shop.call(SHARE, share).await?["shared"], true, "{case}");
                }
                "give" => {
                    let given = shop.give(&decision, &first).await?;
                    assert_eq!(given["changed"], true, "{case}: {given}");
                }
                "take_back" => {
                    let taken = shop.take_back(&decision, &second).await?;
                    assert_eq!(taken["changed"], true, "{case}: {taken}");
                }
                _ => {
                    let taken = shop.take_back_words(conversation(CONVERSATION)).await?;
                    assert_eq!(taken.sentences, 1, "{case}");
                }
            }
            TestResult::Ok(())
        };
        let restore = shop.colleague_calls("core_restore", json!({"memory": theirs}));
        if restore_first {
            // The last row a restore writes, behind the text for search.
            let head = "SELECT 1 FROM proxiima_core.memory_head
                         WHERE handle = (SELECT handle FROM proxiima_core.memory WHERE t = $1)
                           FOR UPDATE";
            let (restored, act) = Box::pin(shop.behind(head, &theirs, restore, act)).await?;
            restored?;
            act?;
        } else {
            let (act, restored) =
                Box::pin(shop.one_after_the_other(&decision, act, restore)).await?;
            act?;
            restored?;
        }
        let has: &[&str] = if action == "give" {
            &[QUEUE, FIFTEEN]
        } else {
            &[]
        };
        assert_eq!(texts(&shop.colleague_why(&theirs).await?), has, "{case}");
        assert_eq!(shop.count(STALE).await?, 0, "{case}");
        assert_eq!(shop.count(DEADLOCKS).await?, 0, "{case}");
        shop.env.shutdown().await;
    }
    Ok(())
}

const DEADLOCKS: &str = "SELECT deadlocks FROM pg_stat_database WHERE datname = current_database()";

/// Two hosts delete a conversation again and again while two agents of the
/// person record, decide, share, give and take back in it. No call fails, none
/// runs into a deadlock, a group never keeps words the person deleted with a
/// deletion that takes them back, and in the end no word is left.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[allow(clippy::too_many_lines)] // two hosts, two agents and a watcher at once
async fn share_beside_two_hosts_that_delete_leaves_no_word() -> TestResult {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
    let shop = Shop::as_editor("proxiima_share_two_hosts").await?;
    let whole = || conversation(CONVERSATION);
    let done = AtomicBool::new(false);
    let [refusals, taken, given, gone] = [(); 4].map(|()| AtomicUsize::new(0));
    let pause = |most: u128| {
        let pause = u64::try_from(Uuid::new_v4().as_u128() % most).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(pause))
    };
    let host = async || {
        while !done.load(SeqCst) {
            let page = shop.take_back_words(whole()).await.expect("a take back");
            taken.fetch_add(page.sentences, SeqCst);
            pause(150).await;
            match shop.erase(shop.person, whole(), TAKEN_BACK).await {
                Ok(_) => {}
                Err(SeriesEraseError::Refused(refusal))
                    if refusal.kind == SeriesEraseRefusalKind::GivenWordsRemain =>
                {
                    refusals.fetch_add(1, SeqCst);
                }
                Err(error) => panic!("a page: {error:?}"),
            }
            pause(400).await;
        }
    };
    let agent = async |who: usize| {
        for at in 0..40 {
            let text = format!("Zebra {who} {at}.");
            let turn = shop
                .call(
                    "core_record_utterance",
                    json!({"conversation_id": CONVERSATION, "speaker": "user", "text": text}),
                )
                .await
                .expect("a turn");
            let made = shop
                .call(
                    DECIDE,
                    json!({"statement": format!("Decision {who} {at}"), "rests_on": [
                        {"turn": handle_of(&turn).expect("a turn"), "anchor": "Zebra"},
                        {"said": format!("Noted zebra {who} {at}."), "speaker": "person",
                         "conversation_id": CONVERSATION}]}),
                )
                .await
                .expect("a decision");
            // Refused as a whole when the turn was deleted before the write.
            let Ok(decision) = handle_of(&made) else {
                assert_eq!(refused(&made), ["turn_not_usable"], "{made}");
                gone.fetch_add(1, SeqCst);
                continue;
            };
            let [first, second] = [0, 1].map(|at| slot(&made, at));
            let mut shared = shop.share(&decision, &[&first]).await.expect("a share");
            if shared["shared"] == false {
                assert_eq!(refused(&shared), ["sentence_gone"], "{shared}");
                gone.fetch_add(1, SeqCst);
                shared = shop.share(&decision, &[]).await.expect("a share");
            }
            assert_eq!(shared["shared"], true, "{shared}");
            let more = shop.give(&decision, &second).await.expect("a gift");
            if more["given"] == true {
                given.fetch_add(1, SeqCst);
            } else {
                assert_eq!(refused(&more), ["sentence_gone"], "{more}");
                gone.fetch_add(1, SeqCst);
            }
            if at % 3 == 0 {
                shop.take_back(&decision, &second)
                    .await
                    .expect("a take back");
            }
        }
    };
    let watch = async {
        let admin = shop.env.admin().await.expect("the store");
        while !done.load(SeqCst) {
            let alone: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM proxiima_core.decision_sentence s
                   JOIN proxiima_core.decision_sentence_original o USING (t, slot)
                  WHERE s.words IS NOT NULL AND o.words IS NULL",
            )
            .fetch_one(&admin)
            .await
            .expect("the rows");
            assert_eq!(alone, 0, "a group has words its person deleted");
            tokio::time::sleep(std::time::Duration::from_millis(3)).await;
        }
        admin.close().await;
    };
    let agents = async {
        tokio::join!(agent(0), agent(1));
        done.store(true, SeqCst);
    };
    tokio::join!(host(), host(), agents, watch);
    while shop.take_back_words(whole()).await?.more_remaining {}
    while shop
        .erase(shop.person, whole(), TAKEN_BACK)
        .await?
        .more_remaining
    {}
    for words in ["Zebra", "zebra", CONVERSATION] {
        assert_eq!(shop.tables_with(words).await?, [] as [String; 0], "{words}");
    }
    assert_eq!(shop.count(STALE).await?, 0);
    assert_eq!(shop.count(DEADLOCKS).await?, 0);
    let counts = [&refusals, &taken, &given, &gone].map(|count| count.load(SeqCst));
    println!("refused pages, taken back, given, gone: {counts:?}");
    assert!(counts[1] > 0 && counts[2] > 0, "{counts:?}");
    shop.env.shutdown().await;
    Ok(())
}

/// Two people give and take back in any order
/// (`Causa.Decisions.no_sequence_changes_the_order_said`). After every step both
/// read what they may read in the order said, also when one of them is erased.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn share_keeps_the_order_said_whoever_gives_and_takes_back() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_two_people").await?;
    let turn = shop.turn("user", 1, "Said long before.").await?;
    let made = noted_against_the_slots(&shop, &[]).await?;
    let mut head = handle_of(&made)?;
    shop.share(&head, &[]).await?;
    // Each sentence in the order said, and whether the colleague said it.
    let mut line = vec![
        ("One.", false, slot(&made, 0)),
        ("Two.", false, slot(&made, 1)),
    ];
    for (at, by_colleague, words, sentence) in [
        (2, true, "Three.", noted("Three.")),
        (
            0,
            false,
            "Said long before.",
            json!({"turn": turn, "anchor": "long before"}),
        ),
        (4, true, "Four.", noted("Four.")),
        (5, false, "Five.", noted("Five.")),
    ] {
        let decide = json!({"statement": words, "supersedes": head, "rests_on": [sentence]});
        let made = if by_colleague {
            shop.colleague_calls(DECIDE, decide).await?
        } else {
            shop.call(DECIDE, decide).await?
        };
        let mine = made["sentences"]
            .as_array()
            .unwrap()
            .iter()
            .find(|sentence| sentence["text"] == words)
            .ok_or("the new sentence")?["sentence"]
            .as_str()
            .unwrap()
            .to_owned();
        line.insert(at, (words, by_colleague, mine));
        let share = json!({"action": "share", "to": shop.group.into_inner(),
                           "decision": made["handle"], "give": []});
        head = handle_of(&if by_colleague {
            shop.colleague_calls(SHARE, share).await?
        } else {
            shop.call(SHARE, share).await?
        })?;
    }
    let mut given = [false; 6];
    let check = async |given: &[bool; 6], step: &str| -> TestResult {
        for colleague in [false, true] {
            let expected: Vec<&str> = line
                .iter()
                .zip(given)
                .filter(|((_, theirs, _), given)| **given || *theirs == colleague)
                .map(|((words, ..), _)| *words)
                .collect();
            let why = if colleague {
                shop.colleague_why(&head).await?
            } else {
                shop.why(&head).await?
            };
            assert_eq!(texts(&why), expected, "{step}, colleague={colleague}");
        }
        assert_eq!(shop.count(STALE).await?, 0, "{step}");
        Ok(())
    };
    let turned = async |at: usize, given: bool| -> TestResult {
        let (_, by_colleague, sentence) = &line[at];
        let action = if given { "give" } else { "take_back" };
        let args = json!({"action": action, "decision": head, "sentence": sentence});
        let done = if *by_colleague {
            shop.colleague_calls(SHARE, args).await?
        } else {
            shop.call(SHARE, args).await?
        };
        assert_eq!(done["changed"], true, "{done}");
        Ok(())
    };
    // Every order of two neighbours comes up, over full and empty lines.
    for (step, at) in [
        3, 0, 5, 2, 1, 4, 0, 3, 2, 5, 3, 2, 0, 4, 1, 3, 1, 4, 5, 0, 5, 0, 1, 4,
    ]
    .into_iter()
    .enumerate()
    {
        given[at] = !given[at];
        turned(at, given[at]).await?;
        check(&given, &format!("step {step} at {at}")).await?;
    }
    for (at, given) in given.iter_mut().enumerate() {
        if !std::mem::replace(given, true) {
            turned(at, true).await?;
        }
    }
    check(&given, "all").await?;

    // The erase of a person takes the originals, and the group keeps the rows.
    let (system, person) = (shop.env.system(), shop.person.as_user());
    shop.env
        .engine()
        .erase_personal_owner(&system, person, "decision-drop".into())
        .await?;
    for (at, given) in [(3, false), (3, true), (4, false), (4, true)] {
        turned(at, given).await?;
        let why = shop.colleague_why(&head).await?;
        let mut read = texts(&why);
        let mut whole: Vec<&str> = line.iter().map(|(words, ..)| *words).collect();
        // The colleague reads their own either way. Once Four was taken back,
        // nothing says that Five stood behind it.
        if at == 4 {
            read.retain(|words| *words != "Four.");
            whole.remove(4);
        }
        assert_eq!(read, whole, "erased, {at} {given}");
        assert_eq!(shop.count(STALE).await?, 0, "erased, {at} {given}");
    }
    shop.env.shutdown().await;
    Ok(())
}

/// `Proxiima.OwnerAuthority.looksInto`, one group per row: a group the person
/// does not write in is answered alike whether it is full, has room or does not
/// exist.
#[tokio::test]
async fn share_tells_nobody_outside_that_a_group_is_full() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_foreign").await?;
    let decision = handle_of(&shop.call(DECIDE, json!({"statement": SLOTS})).await?)?;
    let group = || OwnerId::from(proxiima_core::GroupId::new(Uuid::now_v7()));
    let (full, open, reads_alone, none) = (group(), group(), group(), group());
    let vectors: Value =
        serde_json::from_str(include_str!("../../../../core/tests/ledger_vectors.json"))?;
    let rows = vectors["Proxiima.OwnerAuthority.looksInto"]
        .as_array()
        .unwrap();
    for space in [full, open, reads_alone] {
        shop.env
            .stored_in(shop.colleague, space, Role::admin())
            .await?;
    }
    shop.env
        .store_relation(shop.person, reads_alone, Relation::Viewer)
        .await?;
    for space in [full, reads_alone, shop.group] {
        shop.env.set_space_cap(space, 0).await?;
    }
    let ask = async |tool: &str, to: OwnerId| -> TestResult<String> {
        let mut args = json!({"decision": decision, "to": to.into_inner(), "give": []});
        if tool == SHARE {
            args["action"] = json!("share");
        }
        let answer = shop.call(tool, args).await?;
        Ok(answer
            .to_string()
            .replace(&to.into_inner().to_string(), "the group"))
    };
    for tool in [PREVIEW, SHARE] {
        let unknown = ask(tool, none).await?;
        for row in rows {
            let spaces = match row["in"][0].as_str().unwrap() {
                "writesIn" => vec![shop.group],
                "readsAlone" => vec![reads_alone],
                "notIn" => vec![full, open],
                "doesNotExist" => vec![none],
                other => panic!("unknown group {other}"),
            };
            for space in spaces {
                let answer = ask(tool, space).await?;
                assert_eq!(row["out"], answer.contains("space_full"), "{row}: {answer}");
                assert_eq!(row["out"], answer != unknown, "{row}: {answer}");
            }
        }
        assert!(unknown.contains("no_write_role"), "{unknown}");
    }
    shop.env.shutdown().await;
    Ok(())
}

/// Three decisions of a group where only the neighbours share a sentence. The
/// numbers count what the group has, also in the one at the far end.
#[tokio::test]
async fn share_numbers_leave_no_gap_in_any_decision_beside() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_chain").await?;
    let first = shop
        .call(
            DECIDE,
            json!({"statement": "First", "rests_on": [noted("One.")]}),
        )
        .await?;
    let one = slot(&first, 0);
    let first = handle_of(&first)?;
    shop.share(&first, &[&one]).await?;
    // An admin moves each correction in as a decision of its own.
    let moved_in = async |corrected: &str, words: &str| -> TestResult<String> {
        let made = shop
            .colleague_calls(
                DECIDE,
                json!({"statement": words, "supersedes": corrected, "rests_on": [noted(words)]}),
            )
            .await?;
        let decision = handle_of(&made)?;
        for args in [
            json!({"action": "transfer_to_owner", "entity": decision,
                   "to_owner": shop.group.into_inner()}),
            json!({"action": "give", "decision": decision, "sentence": last(&made)}),
        ] {
            let tool = if args["action"] == "give" {
                SHARE
            } else {
                "core_transfer"
            };
            shop.colleague_calls(tool, args).await?;
        }
        Ok(decision)
    };
    let second = moved_in(&first, "Two.").await?;
    let ours = shop
        .call(
            DECIDE,
            json!({"statement": "Second again", "supersedes": second, "drop": [one],
                   "rests_on": [noted("Three.")]}),
        )
        .await?;
    let share = json!({"action": "share", "to": shop.group.into_inner(),
                       "decision": ours["handle"], "give": [last(&ours)]});
    let second = handle_of(&shop.call(SHARE, share).await?)?;
    let third = moved_in(&second, "Four.").await?;
    assert_eq!(
        texts(&shop.colleague_why(&third).await?),
        ["Two.", "Three.", "Four."]
    );
    let numbers = async || -> TestResult<String> {
        let admin = shop.env.admin().await?;
        let numbers = sqlx::query_scalar(
            "SELECT string_agg(words || \"position\", ' ' ORDER BY \"position\")
               FROM proxiima_core.decision_sentence WHERE owner_id = $1",
        )
        .bind(shop.group.into_inner())
        .fetch_one(&admin)
        .await?;
        admin.close().await;
        Ok(numbers)
    };
    assert_eq!(numbers().await?, "One.1 Two.2 Three.3 Four.4");
    shop.take_back(&first, &one).await?;
    assert_eq!(numbers().await?, "Two.1 Three.2 Four.3");
    shop.env.shutdown().await;
    Ok(())
}

/// A decision leaves a group in which its correction lists its sentences: the
/// one that stays shows no words of it, and is not found by them.
#[tokio::test]
async fn share_of_a_decision_that_leaves_its_correction_in_a_group() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_leaves").await?;
    let (made, _) = shop.slots().await?;
    let decision = handle_of(&made)?;
    shop.share(&decision, &[&slot(&made, 0), &slot(&made, 1)])
        .await?;
    let theirs = shop
        .colleague_calls(
            DECIDE,
            json!({"statement": "Theirs", "supersedes": decision}),
        )
        .await?;
    let theirs = handle_of(&theirs)?;
    let other = OwnerId::from(proxiima_core::GroupId::new(Uuid::now_v7()));
    shop.env
        .stored_in(shop.colleague, other, Role::admin())
        .await?;
    let both = space_authz(shop.colleague, vec![shop.group, other], Role::admin());
    for (entity, to) in [(&theirs, shop.group), (&decision, other)] {
        let args = json!({"action": "transfer_to_owner", "entity": entity,
                          "to_owner": to.into_inner()});
        shop.env
            .call_as_member(shop.colleague, &both, "core_transfer", args)
            .await?;
        assert_eq!(shop.count(STALE).await?, 0, "{entity}");
    }
    assert!(!shop.rows(shop.group).await?.contains("forty"));
    assert_eq!(
        shop.found_by_words(&shop.theirs).await?,
        [] as [String; 0],
        "the correction stays without the words"
    );
    shop.env.shutdown().await;
    Ok(())
}

/// Decisions that share sentences and move into a group one after the other:
/// each is found there by every word it shows, also the one that came first.
#[tokio::test]
async fn share_of_a_decision_that_follows_its_correction_into_a_group() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_arrives").await?;
    let (made, _) = shop.slots().await?;
    let decision = handle_of(&made)?;
    shop.share(&decision, &[&slot(&made, 0), &slot(&made, 1)])
        .await?;
    let theirs = shop
        .colleague_calls(
            DECIDE,
            json!({"statement": "Theirs", "supersedes": decision}),
        )
        .await?;
    let theirs = handle_of(&theirs)?;
    let other = OwnerId::from(proxiima_core::GroupId::new(Uuid::now_v7()));
    shop.env
        .stored_in(shop.colleague, other, Role::admin())
        .await?;
    let both = space_authz(shop.colleague, vec![shop.group, other], Role::admin());
    for entity in [&theirs, &decision] {
        let args = json!({"action": "transfer_to_owner", "entity": entity,
                          "to_owner": other.into_inner()});
        shop.env
            .call_as_member(shop.colleague, &both, "core_transfer", args)
            .await?;
        assert_eq!(shop.count(STALE).await?, 0, "{entity}");
    }
    let mut found = shop.found_by_words(&both).await?;
    found.sort_unstable();
    let mut all = [theirs, decision];
    all.sort_unstable();
    assert_eq!(found, all);
    shop.env.shutdown().await;
    Ok(())
}

/// The version a correction becomes is a row of the group. What the session
/// read before stays out of it, as out of the private version.
#[tokio::test]
async fn share_of_a_correction_names_no_memory_the_session_read() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_read_set").await?;
    let (made, turn) = shop.slots().await?;
    let decision = handle_of(&made)?;
    let note = shop.env.remember("A private note").await?;
    shop.share(&decision, &[]).await?;
    let ours = shop
        .correct(&decision, "Slots are 20 minutes", "Too tight.")
        .await?;
    let mut reads = Vec::new();
    for memory in [&turn, &note] {
        reads.push(proxiima::host::ReadPin::Local {
            memory: proxiima_core::MemoryId::new(Uuid::parse_str(memory)?),
            space: shop.person,
        });
    }
    let authz = shop
        .me
        .clone()
        .with_read_set(proxiima::host::ReadSet::new(reads)?)?;
    let share = json!({"action": "share", "to": shop.group.into_inner(),
                       "decision": handle_of(&ours)?, "give": []});
    let done = shop
        .env
        .call_as_member(shop.person, &authz, SHARE, share)
        .await?;
    assert_eq!(done["shared"], true, "{done}");
    let kept = "SELECT COALESCE(sum(cardinality(m.reads)), 0) FROM proxiima_core.memory m
                  JOIN proxiima_core.decision_v1 d USING (t)";
    assert_eq!(shop.count(kept).await?, 0);
    let export = shop.export(shop.group).await?;
    for memory in [&turn, &note] {
        assert!(!export.contains(memory.as_str()), "{memory}: {export}");
    }
    shop.env.shutdown().await;
    Ok(())
}

/// A correction adds no memory to a group that holds the decision, so a group
/// at its cap takes it.
#[tokio::test]
async fn share_of_a_correction_into_a_full_group() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_full_join").await?;
    let made = shop.call(DECIDE, json!({"statement": SLOTS})).await?;
    let decision = handle_of(&made)?;
    shop.env.set_space_cap(shop.group, 1).await?;
    assert_eq!(shop.share(&decision, &[]).await?["shared"], true);
    let ours = shop
        .correct(&decision, "Slots are 20 minutes", "Too tight.")
        .await?;
    let private = handle_of(&ours)?;
    let sheet = shop.call(PREVIEW, json!({"decision": private})).await?;
    assert_eq!(
        (refused(&sheet), &sheet["can_share"]),
        (vec![], &json!(true))
    );
    let done = shop
        .call(
            SHARE,
            json!({"action": "share", "to": shop.group.into_inner(),
                   "decision": private, "give": []}),
        )
        .await?;
    assert_eq!(done["shared"], true, "{done}");
    let another = shop.call(DECIDE, json!({"statement": "Another"})).await?;
    let another = shop.share(&handle_of(&another)?, &[]).await?;
    assert_eq!(refused(&another), ["space_full"], "one more memory is");
    shop.env.shutdown().await;
    Ok(())
}

/// `Proxiima.Decisions.the_words_of_others_stay_out_of_a_share`: an admin
/// moved a decision with a colleague's sentence into their own space. The
/// sheet shows it as one that stays, and the next group gets what is ticked.
#[tokio::test]
async fn share_preview_ticks_no_words_of_others_that_stay_behind() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_moved").await?;
    let (made, _) = shop.slots().await?;
    let decision = handle_of(&made)?;
    shop.share(&decision, &[&slot(&made, 1)]).await?;
    shop.env
        .engine()
        .move_group_to_personal(&shop.theirs, shop.group.as_group())
        .await?;
    let next = OwnerId::from(proxiima_core::GroupId::new(Uuid::now_v7()));
    let admin = shop
        .env
        .stored_in(shop.colleague, next, Role::admin())
        .await?;
    let ask = async |tool, args| {
        shop.env
            .call_as_member(shop.colleague, &admin, tool, args)
            .await
    };
    let look = json!({"decision": decision, "to": next.into_inner()});
    let sheet = ask(PREVIEW, look).await?;
    assert_eq!(sheet["can_share"], true, "{sheet}");
    assert_eq!(
        sheet["sentences"],
        json!([{"text": FIFTEEN, "speaker": "person", "proof": "noted", "said_at": null,
                "tool": null, "ticked": false, "blocked": "not_the_sayer"}])
    );
    let share = json!({"action": "share", "decision": decision, "give": [],
                       "to": next.into_inner()});
    let done = ask(SHARE, share).await?;
    assert_eq!(done["shared"], true, "{done}");
    let why = shop
        .env
        .read_as_member(
            shop.colleague,
            &admin,
            &format!("proxiima://memory/{decision}/why"),
        )
        .await?;
    assert_eq!(texts(&why), [] as [&str; 0]);
    shop.env.shutdown().await;
    Ok(())
}

/// Decisions whose text for search is not made of the sentences their space
/// has.
const STALE: &str = "SELECT count(*)
   FROM proxiima_core.decision_v1 d
   JOIN proxiima_core.decision_statement listing ON listing.t = d.t
   JOIN proxiima_core.memory_including_forgotten m ON m.t = d.t
   JOIN proxiima_core.projection p ON p.memory_id = d.t,
        LATERAL (SELECT string_agg(s.words, E'\n' ORDER BY o.place, s.\"position\") AS words
                   FROM proxiima_core.decision_sentence s
                   LEFT JOIN proxiima_core.decision_sentence_original o USING (t, slot)
                  WHERE s.slot = ANY(listing.sentences) AND s.owner_id = m.owner_id) has
  WHERE d.given_text IS DISTINCT FROM has.words
     OR p.search_tsv IS DISTINCT FROM proxiima_core.lexical_tsv(p.lexical_language,
            proxiima_core.lexical_join(VARIADIC ARRAY[NULLIF(d.statement, ''),
                                                      NULLIF(has.words, '')]))";

/// A colleague's correction that an admin moved to another group lists
/// sentences the first group holds. They are given and taken back there.
#[tokio::test]
async fn share_of_a_sentence_another_group_holds() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_two_groups").await?;
    let (made, _) = shop.slots().await?;
    let decision = handle_of(&made)?;
    let (first, second) = (slot(&made, 0), slot(&made, 1));
    shop.share(&decision, &[&second]).await?;
    let theirs = handle_of(
        &shop
            .colleague_calls(
                DECIDE,
                json!({"statement": "Theirs", "supersedes": decision}),
            )
            .await?,
    )?;
    let other = OwnerId::from(proxiima_core::GroupId::new(Uuid::now_v7()));
    let admin = shop
        .env
        .stored_in(shop.colleague, other, Role::admin())
        .await?;
    let moved = json!({"action": "transfer_to_owner", "entity": theirs,
                       "to_owner": other.into_inner()});
    shop.env
        .call_as_member(shop.colleague, &admin, "core_transfer", moved)
        .await?;
    let both = space_authz(shop.person, vec![shop.group, other], Role::editor());
    let ask = async |args| {
        shop.env
            .call_as_member(shop.person, &both, SHARE, args)
            .await
    };

    let look = json!({"decision": theirs});
    let sheet = shop
        .env
        .call_as_member(shop.person, &both, PREVIEW, look)
        .await?;
    let offered: Vec<_> = sheet["sentences"]
        .as_array()
        .unwrap()
        .iter()
        .map(|sentence| (&sentence["ticked"], &sentence["blocked"]))
        .collect();
    let elsewhere = json!("held_elsewhere");
    assert_eq!(offered, [(&json!(false), &elsewhere); 2], "{sheet}");
    let before = shop.rows(shop.group).await?;
    for sentence in [&first, &second] {
        let given =
            ask(json!({"action": "give", "decision": theirs, "sentence": sentence})).await?;
        assert_eq!(refused(&given), ["held_elsewhere"], "{given}");
        let shared = ask(json!({"action": "share", "to": other.into_inner(),
                       "decision": theirs, "give": [sentence]}))
        .await?;
        assert_eq!(refused(&shared), ["held_elsewhere"], "{shared}");
    }
    let none =
        ask(json!({"action": "share", "to": other.into_inner(), "decision": theirs, "give": []}))
            .await?;
    assert_eq!(
        none,
        json!({"shared": true, "changed": false, "given": 0, "withheld": 2})
    );
    assert_eq!(shop.rows(shop.group).await?, before);
    assert_eq!(shop.count(STALE).await?, 0);
    assert_eq!(shop.take_back(&theirs, &second).await?["changed"], true);
    assert_eq!(shop.count(STALE).await?, 0);
    shop.env.shutdown().await;
    Ok(())
}

/// The same correction moved into the group that holds the decision, and out
/// of it again: a sentence is given to and taken back from both decisions, and
/// no text for search keeps words that its space does not read.
#[tokio::test]
async fn share_of_a_sentence_two_decisions_of_a_group_list() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_two_series").await?;
    let (made, _) = shop.slots().await?;
    let decision = handle_of(&made)?;
    let (first, second) = (slot(&made, 0), slot(&made, 1));
    shop.share(&decision, &[&second]).await?;
    let theirs = handle_of(
        &shop
            .colleague_calls(
                DECIDE,
                json!({"statement": "Theirs", "supersedes": decision}),
            )
            .await?,
    )?;
    let move_to = async |authz: &ResolvedAuthz, to: OwnerId| {
        let args = json!({"action": "transfer_to_owner", "entity": theirs,
                          "to_owner": to.into_inner()});
        shop.env
            .call_as_member(shop.colleague, authz, "core_transfer", args)
            .await
    };
    move_to(&shop.theirs, shop.group).await?;
    assert_eq!(shop.count(STALE).await?, 0, "moved in");
    assert_eq!(texts(&shop.colleague_why(&theirs).await?), [FIFTEEN]);

    assert_eq!(
        shop.give(&theirs, &first).await?,
        json!({"given": true, "changed": true})
    );
    assert_eq!(shop.count(STALE).await?, 0, "given");
    assert_eq!(
        texts(&shop.colleague_why(&decision).await?),
        [QUEUE, FIFTEEN]
    );
    assert_eq!(shop.take_back(&decision, &second).await?["changed"], true);
    assert!(!shop.rows(shop.group).await?.contains(FIFTEEN));
    assert_eq!(shop.count(STALE).await?, 0, "taken back");

    let other = OwnerId::from(proxiima_core::GroupId::new(Uuid::now_v7()));
    shop.env
        .stored_in(shop.colleague, other, Role::admin())
        .await?;
    let both = space_authz(shop.colleague, vec![shop.group, other], Role::admin());
    move_to(&both, other).await?;
    assert!(!shop.rows(other).await?.contains("forty"));
    assert_eq!(shop.count(STALE).await?, 0, "moved out");
    shop.env.shutdown().await;
    Ok(())
}

/// A server that does not serve the share says so in the preview.
#[tokio::test]
async fn share_preview_says_when_the_server_offers_no_share() -> TestResult {
    let shop = Shop::as_editor("proxiima_share_unserved").await?;
    let made = shop.call(DECIDE, json!({"statement": SLOTS})).await?;
    let decision = handle_of(&made)?;
    let mut unserved = shop.me.clone();
    unserved = unserved.with_served_surface(proxiima_core::ServedSurface::Palette(Vec::new()));
    let look = json!({"decision": decision, "to": shop.group.into_inner()});
    let sheet = shop
        .env
        .call_as_member(shop.person, &unserved, PREVIEW, look)
        .await?;
    assert_eq!(refused(&sheet), ["not_offered"], "{sheet}");
    assert_eq!(sheet["can_share"], false);
    assert_eq!(refused(&shop.preview(&decision).await?), [] as [&str; 0]);
    shop.env.shutdown().await;
    Ok(())
}

/// `Proxiima.Decisions.join` compares the head as it writes: a version the
/// group gets after the look is not replaced unseen.
#[tokio::test(flavor = "multi_thread")]
async fn share_of_a_correction_beside_another_replaces_no_unseen_version() -> TestResult {
    let shop = std::sync::Arc::new(Shop::as_editor("proxiima_share_head_race").await?);
    let made = shop.call(DECIDE, json!({"statement": SLOTS})).await?;
    let decision = handle_of(&made)?;
    shop.share(&decision, &[]).await?;
    let ours = shop.correct(&decision, "Mine", "Because of me.").await?;
    let theirs = shop
        .colleague_calls(
            DECIDE,
            json!({"statement": "Theirs", "supersedes": decision}),
        )
        .await?;
    let (other, theirs) = (shop.clone(), handle_of(&theirs)?);
    meanwhile(shop.person, async move {
        let share = json!({"action": "share", "to": other.group.into_inner(),
                           "decision": theirs, "give": []});
        let done = other.colleague_calls(SHARE, share).await?;
        assert_eq!(done["shared"], true, "{done}");
        Ok(())
    });
    let before = shop.rows(shop.person).await?;
    let share = json!({"action": "share", "to": shop.group.into_inner(),
                       "decision": ours["handle"], "give": []});
    let answer = shop.call(SHARE, share).await?;
    assert_eq!(refused(&answer), ["head_moved"], "{answer}");
    assert_eq!(answer["refusals"][0]["statement"], "Theirs");
    assert_eq!(shop.rows(shop.person).await?, before);
    assert_eq!(
        shop.count("SELECT count(*) FROM proxiima_core.decision_v1")
            .await?,
        3,
        "the first version, theirs and the private one"
    );
    let shop = std::sync::Arc::into_inner(shop).ok_or("the other act is done")?;
    shop.env.shutdown().await;
    Ok(())
}

/// `Proxiima.Decisions.a_correction_of_nothing_is_refused`, compared as the
/// version is written: after the look an admin moves the corrected decision
/// into another group of the person, moves all of the group into their own
/// space, or forgets the decision. The correction joins it nowhere and stays
/// private.
#[tokio::test(flavor = "multi_thread")]
async fn share_of_a_correction_beside_the_end_of_what_it_corrects() -> TestResult {
    for case in ["to another group", "to the admin", "forgotten"] {
        let shop = std::sync::Arc::new(Shop::as_editor("proxiima_share_gone_race").await?);
        let other = OwnerId::from(proxiima_core::GroupId::new(Uuid::now_v7()));
        shop.env
            .stored_in(shop.colleague, other, Role::admin())
            .await?;
        shop.env
            .store_relation(shop.person, other, Relation::Editor)
            .await?;
        shop.env
            .store_relation(shop.colleague, shop.group, Relation::Admin)
            .await?;
        let made = shop.call(DECIDE, json!({"statement": SLOTS})).await?;
        let decision = handle_of(&made)?;
        shop.share(&decision, &[]).await?;
        let ours = shop.correct(&decision, "Mine", "Because of me.").await?;
        let (admin, moved) = (shop.clone(), decision.clone());
        meanwhile(shop.person, async move {
            if case == "forgotten" {
                let forget = json!({"memory": moved});
                admin.colleague_calls("core_forget", forget).await?;
                return Ok(());
            }
            if case == "to the admin" {
                let group = admin.group.as_group();
                let engine = admin.env.engine();
                engine.move_group_to_personal(&admin.theirs, group).await?;
                return Ok(());
            }
            let both = space_authz(admin.colleague, vec![admin.group, other], Role::admin());
            let args = json!({"action": "transfer_to_owner", "entity": moved,
                              "to_owner": other.into_inner()});
            admin
                .env
                .call_as_member(admin.colleague, &both, "core_transfer", args)
                .await?;
            Ok(())
        });
        let before = shop.rows(shop.person).await?;
        let share = json!({"action": "share", "to": shop.group.into_inner(),
                           "decision": ours["handle"],
                           "give": [slot(&ours, 0)]});
        let answer = shop.call(SHARE, share).await?;
        assert_eq!(refused(&answer), ["corrected_gone"], "{case}: {answer}");
        assert_eq!(shop.rows(shop.person).await?, before, "{case}");
        assert_eq!(
            shop.count("SELECT count(*) FROM proxiima_core.decision_v1")
                .await?,
            2,
            "{case}: the decision and the private correction"
        );
        let shop = std::sync::Arc::into_inner(shop).ok_or("the other act is done")?;
        shop.env.shutdown().await;
    }
    Ok(())
}

/// The store itself keeps a private correction that a Goal came to rest on
/// after the look.
#[tokio::test(flavor = "multi_thread")]
async fn share_of_a_correction_beside_a_new_goal_erases_nothing() -> TestResult {
    let shop = std::sync::Arc::new(Shop::as_editor("proxiima_share_goal_race").await?);
    let made = shop.call(DECIDE, json!({"statement": SLOTS})).await?;
    let decision = handle_of(&made)?;
    let target = shop.env.interpret("The queue is long", &decision).await?;
    shop.share(&decision, &[]).await?;
    let ours = shop.correct(&decision, "Mine", "Because of me.").await?;
    let private = handle_of(&ours)?;
    let (other, evidence) = (shop.clone(), private.clone());
    meanwhile(shop.person, async move {
        other
            .env
            .set_goal(&[&evidence], &target, "Mine it is")
            .await?;
        Ok(())
    });
    let before = (shop.rows(shop.person).await?, shop.rows(shop.group).await?);
    let share =
        json!({"action": "share", "to": shop.group.into_inner(), "decision": private, "give": []});
    let answer = shop.call(SHARE, share).await?;
    assert_eq!(refused(&answer), ["goal_rests_on_it"], "{answer}");
    assert_eq!(
        before,
        (shop.rows(shop.person).await?, shop.rows(shop.group).await?)
    );
    let shop = std::sync::Arc::into_inner(shop).ok_or("the other act is done")?;
    shop.env.shutdown().await;
    Ok(())
}
