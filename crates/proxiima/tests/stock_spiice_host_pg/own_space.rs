//! `core_decide` writes to the caller's own space
//! (`Proxiima.OwnerAuthority.ownSpace`), over HTTP, for each kind of sign-in.

use std::sync::Arc;

use proxiima_core::{
    AuthError, AuthPath, Authenticator, AuthzContext, Credentials, OwnerId, UserId,
};

use super::*;

#[path = "share.rs"]
mod share;

const DECIDE: &str = "core_decide";
const TURN: &str = "At nine there were forty people outside. It was cold.";
const QUEUE: &str = "At nine there were forty people outside.";
/// What the instructions say of a decision where nobody can record one.
const REMEMBER_A_DECISION: &str = "each preference, decision, who does what";

/// The host's own sign-in: the bearer names a person and the one space it is
/// confined to, a group or the person's own.
struct Confined;

#[async_trait::async_trait]
impl Authenticator for Confined {
    async fn authenticate(&self, credentials: &Credentials) -> Result<AuthzContext, AuthError> {
        let Credentials::Bearer(token) = credentials;
        let ids: Vec<Uuid> = token.split('.').filter_map(|id| id.parse().ok()).collect();
        let [person, space] = ids[..] else {
            return Err(AuthError::InvalidCredentials);
        };
        let (own, space) = (OwnerId::new(person), OwnerId::new(space));
        let elsewhere = (space != own).then_some((space, proxiima::Role::admin()));
        AuthzContext::for_subject_with_role(UserId::new(person), elsewhere, AuthPath::HostBearer)
            .narrowed_to_owner(space)
            .ok_or(AuthError::InvalidCredentials)
    }
}

struct ConfiningHost;

impl SpiiceBundle for ConfiningHost {
    fn register(_registry: &mut SpiiceRegistry) -> Result<(), SpiiceRegistryError> {
        Ok(())
    }

    fn migrators() -> Vec<NamedMigrator> {
        Vec::new()
    }
}

impl SpiiceApp for ConfiningHost {
    fn app_info() -> AppInfo {
        SpiiceHost::app_info()
    }

    fn configure(builder: RuntimeBuilder) -> RuntimeBuilder {
        SpiiceHost::configure(builder).authenticator(Arc::new(Confined))
    }
}

/// One signed-in client.
struct Client {
    http: reqwest::Client,
    base: String,
    bearer: String,
    session: String,
    instructions: String,
}

impl Client {
    async fn open(base: &str, bearer: String, owner: Uuid) -> TestResult<Self> {
        let http = reqwest::Client::new();
        let hello = initialize(&http, base, &bearer, Some(&owner.to_string())).await?;
        let hello = sse_json(hello).await?;
        let session = open_session(&http, base, &bearer, Some(&owner.to_string())).await?;
        Ok(Self {
            http,
            base: base.to_owned(),
            bearer,
            session,
            // A request that may use no tool is taught nothing.
            instructions: hello["result"]["instructions"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        })
    }

    async fn rpc(&self, method: &str, params: Value) -> TestResult<Value> {
        let (http, base) = (&self.http, &self.base);
        mcp_rpc(
            http,
            base,
            &self.bearer,
            &self.session,
            method,
            &params,
            &[],
        )
        .await
    }

    async fn call(&self, tool: &str, arguments: Value) -> TestResult<Value> {
        self.rpc("tools/call", json!({"name": tool, "arguments": arguments}))
            .await
    }

    async fn turn(&self) -> TestResult<Value> {
        let turn = json!({"conversation_id": "codex/7f3a", "speaker": "user", "text": TURN,
                          "observed_at": "2026-03-02T09:01:00Z", "idempotency_key": "turn"});
        let stored = tool_output(&self.call("core_record_utterance", turn).await?)?;
        Ok(stored["handle"].clone())
    }

    /// Whether the client is offered `core_decide`: the list, the
    /// instructions and the description of `core_remember` agree.
    async fn is_offered_deciding(&self) -> TestResult<bool> {
        let listed = self.rpc("tools/list", json!({})).await?;
        let tools = listed["result"]["tools"].as_array().ok_or("tools")?;
        let listed = tools.iter().any(|tool| tool["name"] == DECIDE);
        assert_eq!(listed, self.instructions.contains(DECIDE));
        if let Some(remember) = tools.iter().find(|tool| tool["name"] == "core_remember") {
            assert_eq!(listed, remember["description"].to_string().contains(DECIDE));
        }
        Ok(listed)
    }

    /// Every way to name a sentence is refused alike, so the answer tells
    /// nothing about a stored turn.
    async fn is_refused_deciding(&self, turn: &Value, why: &str) -> TestResult {
        let named = |rests_on: Value| json!({"statement": "Open earlier", "rests_on": [rests_on]});
        for rests_on in [
            json!({"turn": turn, "anchor": "forty people"}),
            json!({"turn": turn, "anchor": "nobody at all"}),
            json!({"said": QUEUE, "speaker": "person", "conversation_id": "codex/7f3a"}),
            json!({"said": "Nobody came.", "speaker": "person", "conversation_id": "codex/7f3a"}),
        ] {
            let answer = self.call(DECIDE, named(rests_on)).await?;
            assert_eq!(answer["result"]["isError"], true, "{answer}");
            let text = answer["result"]["content"][0]["text"].as_str();
            assert!(text.is_some_and(|text| text.contains(why)), "{answer}");
            assert!(!answer.to_string().contains("forty"), "{answer}");
        }
        Ok(())
    }
}

/// Who holds the decisions and who the originals of their sentences.
async fn holders(stack: &Stack) -> TestResult<(Vec<Uuid>, Vec<Uuid>)> {
    let pool = sqlx::PgPool::connect(&proxiima_pg_testkit::db_url(stack.database.name())).await?;
    let decisions = sqlx::query_scalar(
        "SELECT m.owner_id FROM proxiima_core.decision_v1 d
           JOIN proxiima_core.memory m ON m.t = d.t",
    )
    .fetch_all(&pool)
    .await?;
    let originals =
        sqlx::query_scalar("SELECT owner_id FROM proxiima_core.decision_sentence_original")
            .fetch_all(&pool)
            .await?;
    pool.close().await;
    Ok((decisions, originals))
}

/// A forwarded request for a person decides in that person's space, as their
/// own sign-in does, and never in the forwarder's.
#[tokio::test]
async fn a_decision_forwarded_for_a_person_is_theirs() {
    let stack = Stack::new().await;
    let result: TestResult = async {
        let (running, base) = stack.boot(&[]).await?;
        stack.register_person(stack.member).await?;
        let bearer = stack.idp.bearer_for_owner(FORWARDER_SUB, stack.member)?;
        let forwarded = Client::open(&base, bearer, stack.member).await?;
        assert!(forwarded.is_offered_deciding().await?);
        let turn = forwarded.turn().await?;
        let decided = json!({"statement": "Open earlier",
                             "rests_on": [{"turn": turn, "anchor": "forty people"}]});
        let made = tool_output(&forwarded.call(DECIDE, decided).await?)?;
        assert_eq!(made["sentences"][0]["proof"], "proven", "{made}");
        assert_eq!(
            holders(&stack).await?,
            (vec![stack.member], vec![stack.member])
        );

        let theirs = Client::open(&base, stack.idp.bearer(MEMBER_SUB)?, stack.member).await?;
        let uri = format!(
            "proxiima://memory/{}/why",
            made["handle"].as_str().ok_or("handle")?
        );
        for client in [&forwarded, &theirs] {
            let why = client.rpc("resources/read", json!({"uri": uri})).await?;
            let why = why["result"]["contents"][0]["text"].as_str().ok_or("why")?;
            let why: Value = serde_json::from_str(why)?;
            assert_eq!(
                why["decision"]["visible_to"],
                json!({"kind": "person", "owner": stack.member})
            );
            assert_eq!(why["sentences"]["items"][0]["text"], QUEUE, "{why}");
        }
        running.shutdown().await;
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("a decision forwarded for a person");
}

/// A request for a group has no own space, whoever sends it.
#[tokio::test]
async fn nobody_decides_for_a_group() {
    let stack = Stack::new().await;
    let result: TestResult = async {
        let group = stack.new_group().await?;
        let (running, base) = stack.boot(&[]).await?;
        let bearer = stack.idp.bearer_for_owner(FORWARDER_SUB, group)?;
        let forwarded = Client::open(&base, bearer, group).await?;
        let turn = forwarded.turn().await?;
        assert!(!forwarded.is_offered_deciding().await?);
        assert!(forwarded.instructions.contains(REMEMBER_A_DECISION));
        forwarded
            .is_refused_deciding(&turn, "has no own space")
            .await?;
        running.shutdown().await;

        let (running, base) = stack.boot_app::<(ConfiningHost,)>(&[]).await?;
        let bearer = format!("Bearer {}.{group}", stack.member);
        let confined = Client::open(&base, bearer, group).await?;
        assert!(!confined.is_offered_deciding().await?);
        assert!(confined.instructions.contains(REMEMBER_A_DECISION));
        confined
            .is_refused_deciding(&turn, "has no own space")
            .await?;
        assert_eq!(holders(&stack).await?, (Vec::new(), Vec::new()));
        running.shutdown().await;
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("a request for a group");
}

/// A forwarded request whose party reads no Facts writes none, and learns
/// nothing about a turn from the refusal.
#[tokio::test]
async fn a_forwarded_request_that_reads_no_facts_quotes_no_turn() {
    let stack = Stack::new().await;
    let result: TestResult = async {
        let (running, base) = stack.boot(&[]).await?;
        stack.register_person(stack.member).await?;
        let bearer = stack.idp.bearer_for_owner(FORWARDER_SUB, stack.member)?;
        let turn = Client::open(&base, bearer, stack.member)
            .await?
            .turn()
            .await?;

        let writer = proxiima_core::WriterAttribution {
            by: stack.member,
            via: None,
        };
        let bearer = stack.idp.bearer_with_claims(
            FORWARDER_SUB,
            Some((stack.member, writer)),
            &[("read", json!("none"))],
        )?;
        let blind = Client::open(&base, bearer, stack.member).await?;
        assert!(!blind.is_offered_deciding().await?);
        blind
            .is_refused_deciding(&turn, "may not write to your own space")
            .await?;
        assert_eq!(holders(&stack).await?, (Vec::new(), Vec::new()));
        running.shutdown().await;
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("a forwarded request that reads no Facts");
}
