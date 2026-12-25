//! `core_share` over HTTP for each kind of sign-in: whose sentences a take back
//! takes, and who hands something to a group
//! (`Proxiima.OwnerAuthority.handsOver`, `Proxiima.Decisions.takeBackAnswer`).

use super::*;
use proxiima_core::{GroupId, Relation};

const SHARE: &str = "core_share";
const ITS: &str = "Forty people were outside.";
const THEIRS: &str = "The hall was cold.";

/// A group with a decision of the forwarder and one of the member, each shared
/// with one sentence, and a private one of the member. All were made while the
/// forwarder still signed in for itself: a forwarding subject cannot.
struct Shared {
    group: Uuid,
    forwarders: Value,
    members: Value,
    private: Value,
}

impl Shared {
    async fn new(stack: &Stack) -> TestResult<Self> {
        let (running, base) = nobody_forwards(stack).await?;
        let group = stack.new_group().await?;
        let pool =
            sqlx::PgPool::connect(&proxiima_pg_testkit::db_url(stack.database.name())).await?;
        for person in [stack.forwarder, stack.member] {
            stack.register_person(person).await?;
            proxiima_storage_pg::test_fixtures::add_member(
                &pool,
                GroupId::new(group),
                OwnerId::new(person),
                Relation::Editor,
            )
            .await?;
        }
        pool.close().await;
        let mut made = Vec::new();
        for (sub, person, said) in [
            (FORWARDER_SUB, stack.forwarder, ITS),
            (MEMBER_SUB, stack.member, THEIRS),
        ] {
            let own = Client::open(&base, stack.idp.bearer(sub)?, person).await?;
            let decision = own.decide(said).await?;
            let share = json!({"action": "share", "decision": decision["handle"],
                               "give": [sentence(&decision)], "to": group});
            let done = own.share(share).await?;
            assert_eq!(done["given"], 1, "{done}");
            made.push(decision);
        }
        let own = Client::open(&base, stack.idp.bearer(MEMBER_SUB)?, stack.member).await?;
        let private = own.decide("Nobody knows this.").await?;
        running.shutdown().await;
        let [forwarders, members] = made.try_into().map_err(|_| "two decisions")?;
        Ok(Self {
            group,
            forwarders,
            members,
            private,
        })
    }

    /// What the group has: the words of its rows, in the order of the words.
    async fn given(&self, stack: &Stack) -> TestResult<Vec<String>> {
        let pool =
            sqlx::PgPool::connect(&proxiima_pg_testkit::db_url(stack.database.name())).await?;
        let words = sqlx::query_scalar(
            "SELECT words FROM proxiima_core.decision_sentence
              WHERE owner_id = $1 AND words IS NOT NULL ORDER BY words",
        )
        .bind(self.group)
        .fetch_all(&pool)
        .await?;
        pool.close().await;
        Ok(words)
    }

    /// Everything that hands something to a group, for each decision here.
    fn handing_over(&self) -> Vec<Value> {
        let mut calls = Vec::new();
        for decision in [&self.forwarders, &self.members, &self.private] {
            let (handle, said) = (&decision["handle"], sentence(decision));
            calls.extend([
                json!({"action": "preview", "decision": handle}),
                json!({"action": "preview", "decision": handle, "to": self.group}),
                json!({"action": "share", "decision": handle, "to": self.group, "give": []}),
                json!({"action": "share", "decision": handle, "to": self.group, "give": [said]}),
                json!({"action": "give", "decision": handle, "sentence": said}),
            ]);
        }
        calls
    }
}

/// A host at which each person signs in for themselves.
async fn nobody_forwards(stack: &Stack) -> TestResult<(RunningProxiima, String)> {
    let nobody = Uuid::now_v7().to_string();
    stack
        .boot(&[("PROXIIMA_FORWARDER_SUBJECTS", nobody.as_str())])
        .await
}

fn sentence(decision: &Value) -> &Value {
    &decision["sentences"][0]["sentence"]
}

impl Client {
    async fn decide(&self, said: &str) -> TestResult<Value> {
        let decision = json!({"statement": format!("Because: {said}"),
                              "rests_on": [{"said": said, "speaker": "person"}]});
        tool_output(&self.call(DECIDE, decision).await?)
    }

    async fn share(&self, args: Value) -> TestResult<Value> {
        tool_output(&self.call(SHARE, args).await?)
    }

    async fn take_back(&self, decision: &Value) -> TestResult<Value> {
        self.share(json!({"action": "take_back", "sentence": sentence(decision)}))
            .await
    }

    /// Whether the client is offered `core_share`: the list and the how-to
    /// agree.
    async fn is_offered_sharing(&self) -> TestResult<bool> {
        let listed = self.rpc("tools/list", json!({})).await?;
        let listed = listed["result"]["tools"]
            .as_array()
            .ok_or("tools")?
            .iter()
            .any(|tool| tool["name"] == SHARE);
        let how_to = json!({"uri": "proxiima://how-to"});
        let how_to = self.rpc("resources/read", how_to).await?.to_string();
        assert_eq!(listed, how_to.contains(SHARE), "{how_to}");
        Ok(listed)
    }

    /// Nothing that hands something over goes through or names a group.
    async fn hands_nothing_over(&self, shared: &Shared) -> TestResult {
        for args in shared.handing_over() {
            let answer = self.share(args.clone()).await?;
            assert_eq!(
                answer["refusals"],
                json!([{"code": "needs_own_sign_in"}]),
                "{args}: {answer}"
            );
            assert!(!answer.to_string().contains(&shared.group.to_string()));
            assert!(answer.get("sentences").is_none(), "{answer}");
        }
        Ok(())
    }

    /// Without an own space every action is refused, and none is offered.
    async fn has_no_own_space(&self, shared: &Shared) -> TestResult {
        assert!(!self.is_offered_sharing().await?);
        let mut calls = shared.handing_over();
        for decision in [&shared.forwarders, &shared.members] {
            calls.push(json!({"action": "take_back", "sentence": sentence(decision)}));
        }
        for args in calls {
            let answer = self.call(SHARE, args.clone()).await?;
            assert_eq!(answer["result"]["isError"], true, "{args}: {answer}");
            let text = answer["result"]["content"][0]["text"].as_str();
            assert!(
                text.is_some_and(|text| text.contains("has no own space")),
                "{args}: {answer}"
            );
        }
        Ok(())
    }
}

/// A forwarder has shared a sentence of its own. A request it forwards for the
/// member takes back the member's and never its own, and hands nothing over.
#[tokio::test]
async fn a_forwarder_keeps_its_own_sentences() {
    let stack = Stack::new().await;
    let result: TestResult = async {
        let shared = Shared::new(&stack).await?;
        let (running, base) = stack.boot(&[]).await?;
        let bearer = stack.idp.bearer_for_owner(FORWARDER_SUB, stack.member)?;
        let forwarded = Client::open(&base, bearer, stack.member).await?;
        assert!(forwarded.is_offered_sharing().await?);

        let answer = forwarded.take_back(&shared.forwarders).await?;
        assert_eq!(answer, json!({"given": false, "changed": false}));
        forwarded.hands_nothing_over(&shared).await?;
        assert_eq!(shared.given(&stack).await?, [ITS, THEIRS]);

        let answer = forwarded.take_back(&shared.members).await?;
        assert_eq!(answer, json!({"given": false, "changed": true}));
        assert_eq!(shared.given(&stack).await?, [ITS]);
        running.shutdown().await;

        // Its own sign-in takes its own.
        let (running, base) = nobody_forwards(&stack).await?;
        let own = Client::open(&base, stack.idp.bearer(FORWARDER_SUB)?, stack.forwarder).await?;
        assert_eq!(own.take_back(&shared.forwarders).await?["changed"], true);
        assert_eq!(shared.given(&stack).await?, [] as [&str; 0]);
        running.shutdown().await;
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("a forwarder with sentences of its own");
}

/// A forwarded request that may not write in the person's own space takes
/// nothing back and is told so.
#[tokio::test]
async fn a_forwarded_reader_takes_nothing_back() {
    let stack = Stack::new().await;
    let result: TestResult = async {
        let shared = Shared::new(&stack).await?;
        let (running, base) = stack.boot(&[("PROXIIMA_FORWARDER_ROLE", "viewer")]).await?;
        let bearer = stack.idp.bearer_for_owner(FORWARDER_SUB, stack.member)?;
        let reader = Client::open(&base, bearer, stack.member).await?;
        assert!(!reader.is_offered_sharing().await?);
        for decision in [&shared.forwarders, &shared.members] {
            let args = json!({"action": "take_back", "sentence": sentence(decision)});
            let answer = reader.call(SHARE, args).await?;
            assert_eq!(answer["result"]["isError"], true, "{answer}");
            let text = answer["result"]["content"][0]["text"].as_str();
            assert!(
                text.is_some_and(|text| text.contains("may not write to your own space")),
                "{answer}"
            );
        }
        assert_eq!(shared.given(&stack).await?, [ITS, THEIRS]);
        running.shutdown().await;
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("a forwarded reader");
}

/// A request for a group shares nothing, gives nothing and takes nothing back,
/// although the person who sends it has given that very group a sentence.
#[tokio::test]
async fn a_request_for_a_group_changes_no_sentence() {
    let stack = Stack::new().await;
    let result: TestResult = async {
        let shared = Shared::new(&stack).await?;
        let (running, base) = stack.boot(&[]).await?;
        let group = shared.group;
        let bearer = stack.idp.bearer_for_owner(FORWARDER_SUB, group)?;
        let forwarded = Client::open(&base, bearer, group).await?;
        forwarded.has_no_own_space(&shared).await?;
        running.shutdown().await;

        let (running, base) = stack.boot_app::<(ConfiningHost,)>(&[]).await?;
        let elsewhere = stack.new_group().await?;
        for confined_to in [group, elsewhere] {
            let bearer = format!("Bearer {}.{confined_to}", stack.member);
            let confined = Client::open(&base, bearer, confined_to).await?;
            confined.has_no_own_space(&shared).await?;
        }
        assert_eq!(shared.given(&stack).await?, [ITS, THEIRS]);

        // Confined to their own space, a person takes back and hands nothing
        // out of it.
        let bearer = format!("Bearer {0}.{0}", stack.member);
        let confined = Client::open(&base, bearer, stack.member).await?;
        assert!(confined.is_offered_sharing().await?);
        confined.hands_nothing_over(&shared).await?;
        assert_eq!(shared.given(&stack).await?, [ITS, THEIRS]);
        assert_eq!(confined.take_back(&shared.members).await?["changed"], true);
        assert_eq!(shared.given(&stack).await?, [ITS]);
        running.shutdown().await;
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("a request for a group");
}
