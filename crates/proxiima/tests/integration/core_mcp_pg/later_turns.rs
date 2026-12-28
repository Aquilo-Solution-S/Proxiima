//! What was said later on the matter a recall found.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use proxiima_core::OwnerId;
use proxiima_core::embedding::{BoundEmbeddingClient, EmbeddingClient, LlmError};
use proxiima_core::test_fixtures::TestEmbeddingRouter;
use serde_json::{Value, json};

use super::{TwoOwnerFixture, call_test_model_tool, clone_split_core_db};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// Texts are as near as the words they share.
#[derive(Debug)]
struct SharedWords {
    model: &'static str,
    texts: Mutex<Vec<String>>,
    /// Whether it refuses a text of several lines, as a talk's words are.
    refuses_talks: AtomicBool,
    hands_over: Mutex<Option<HandOver>>,
}

/// The route of `owner` goes on to `next` once a text was embedded.
#[derive(Debug)]
struct HandOver {
    router: Arc<TestEmbeddingRouter>,
    owner: OwnerId,
    next: Arc<SharedWords>,
}

impl SharedWords {
    const WIDTH: usize = 768;

    fn new(model: &'static str) -> Arc<Self> {
        Arc::new(Self {
            model,
            texts: Mutex::default(),
            refuses_talks: AtomicBool::new(false),
            hands_over: Mutex::default(),
        })
    }

    fn texts(&self) -> Vec<String> {
        self.texts.lock().expect("texts").clone()
    }
}

#[async_trait::async_trait]
impl EmbeddingClient for SharedWords {
    async fn embed(&self, text: &str) -> Result<Vec<f32>, LlmError> {
        self.texts.lock().expect("texts").push(text.to_owned());
        if self.refuses_talks.load(Ordering::SeqCst) && text.contains('\n') {
            return Err(LlmError::Retryable {
                status: None,
                retry_after: None,
                message: "refused".into(),
            });
        }
        if let Some(HandOver {
            router,
            owner,
            next,
        }) = self.hands_over.lock().expect("next").take()
        {
            router.set_owner(
                owner,
                Some(BoundEmbeddingClient::bind(next).expect("a client")),
            );
        }
        let mut vector = vec![0.0; Self::WIDTH];
        for word in text.split(|c: char| !c.is_alphanumeric()) {
            let place = word
                .bytes()
                .fold(7_usize, |sum, byte| sum * 31 % 751 + usize::from(byte));
            vector[place % Self::WIDTH] += f32::from(u8::from(!word.is_empty()));
        }
        Ok(vector)
    }

    fn model_id(&self) -> &str {
        self.model
    }

    fn dim(&self) -> usize {
        Self::WIDTH
    }
}

/// Who says what in which conversation, on which day of March.
type Said<'a> = (u8, &'a str, &'a str, &'a str);

/// A caller with a space of their own and a group's, each with a provider.
struct Home {
    fixture: TwoOwnerFixture,
    own: Arc<SharedWords>,
    group: Arc<SharedWords>,
}

impl Home {
    async fn boot(db_name: &str) -> TestResult<Self> {
        let fixture = TwoOwnerFixture::boot(db_name).await?;
        let (own, group) = (SharedWords::new("own"), SharedWords::new("group"));
        for (owner, client) in [(fixture.personal, &own), (fixture.shared, &group)] {
            let client = BoundEmbeddingClient::bind(client.clone())?;
            fixture.router.set_owner(owner, Some(client));
        }
        Ok(Self {
            fixture,
            own,
            group,
        })
    }

    async fn call(&self, tool: &str, args: Value) -> TestResult<Value> {
        let home = &self.fixture;
        Ok(
            call_test_model_tool(&home.tools, home.authz.clone(), home.personal, tool, args)
                .await?,
        )
    }

    async fn say(&self, space: &str, turns: &[Said<'_>]) -> TestResult {
        for (day, conversation, speaker, text) in turns {
            let said = json!({"space": space, "conversation_id": conversation,
                "speaker": speaker, "text": text,
                "observed_at": format!("2026-03-0{day}T09:00:00Z")});
            self.call("core_record_utterance", said).await?;
        }
        let engine = self.fixture.built.host().engine();
        engine.drain_embedding_jobs(20).await?;
        Ok(())
    }

    /// A recall of one matching turn from the caller's own space.
    async fn recall_own(&self) -> TestResult<(Vec<String>, Value)> {
        self.recall(json!({"query": QUESTION, "limit": 1, "space": "current"}))
            .await
    }

    /// The texts of the turns a recall shows, and its answer.
    async fn recall(&self, question: Value) -> TestResult<(Vec<String>, Value)> {
        let answer = self.call("core_recall", question).await?;
        let turns = answer["conversations"]["turns"].as_array().ok_or("turns")?;
        let said = |turn: &Value| turn["sketch"].as_str().map(str::to_owned);
        let texts = turns.iter().map(said).collect::<Option<_>>();
        Ok((texts.ok_or("sketch")?, answer))
    }
}

const QUESTION: &str = "who minds our hut in winter";

/// A talk that changes a matter may share no word with the question about it,
/// only with the talk that opened it. A recall shows it beside that one.
#[tokio::test]
async fn a_recall_shows_what_was_said_later_on_the_matter_it_found() -> TestResult {
    let split_db = clone_split_core_db("proxiima_later_turns").await?;
    let home = Home::boot(split_db.name()).await?;
    let own = [
        (1, "codex/before", "user", "Detlef has a good key"),
        (2, "codex/hut", "user", "who minds our hut"),
        (3, "codex/hut", "agent", "Detlef minds our hut in winter"),
        (4, "codex/hut", "user", "good, Detlef has a key"),
        (5, "codex/changed", "user", "Detlef is ill, Edda has a key"),
        (6, "codex/changed", "agent", "Detlef minds it no more"),
        (7, "codex/card", "user", "Detlef sent me a card today"),
        (8, "codex/other", "user", "trains run late again"),
    ];
    home.say("current", &own).await?;
    let group = [(1, "codex/group", "user", "Detlef sold his ladder")];
    home.say(&home.fixture.shared_space, &group).await?;
    let stored = home.own.texts().len();

    let (texts, _) = home.recall_own().await?;

    assert_eq!(
        texts,
        [
            "Detlef sent me a card today",
            "Detlef minds it no more",
            "Detlef minds our hut in winter"
        ],
        "of its space's two nearest later talks the nearest turn, newest first, and \
         none of the nearer talk before it"
    );
    let talk = "who minds our hut\nDetlef minds our hut in winter\ngood, Detlef has a key";
    assert_eq!(
        home.own.texts()[stored..],
        [QUESTION.to_owned(), format!("{QUESTION}\n{talk}")]
    );

    // Over both spaces the best turn is the group's, whose list it leads too. Its
    // words go to the group's provider alone, and what was said later on Detlef
    // in the other space is not asked for.
    let (own, group) = (home.own.texts().len(), home.group.texts().len());
    let (texts, _) = home.recall(json!({"query": QUESTION, "limit": 1})).await?;
    assert_eq!(texts, ["Detlef sold his ladder"]);
    assert_eq!(home.own.texts()[own..], [QUESTION]);
    assert_eq!(
        home.group.texts()[group..],
        [
            QUESTION.to_owned(),
            format!("{QUESTION}\nDetlef sold his ladder")
        ]
    );

    // The owner's route moves on while the question is asked: the talk's words go
    // to the provider that holds then.
    let (own, next) = (home.own.texts().len(), SharedWords::new("own"));
    *home.own.hands_over.lock().expect("next") = Some(HandOver {
        router: home.fixture.router.clone(),
        owner: home.fixture.personal,
        next: next.clone(),
    });
    let (texts, _) = home.recall_own().await?;
    assert_eq!(texts.len(), 3, "{texts:?}");
    assert_eq!(home.own.texts()[own..], [QUESTION]);
    assert_eq!(next.texts(), [format!("{QUESTION}\n{talk}")]);
    home.fixture.shutdown().await;
    Ok(())
}

/// The later turns change nothing the answer says of the matches: `has_more` is
/// true while one is not shown, a fork is one talk with its original, and where
/// the second question fails the first one's answer stands and says so.
#[tokio::test]
async fn later_turns_leave_the_rest_of_the_answer_true() -> TestResult {
    let split_db = clone_split_core_db("proxiima_later_turns_rest").await?;
    let home = Home::boot(split_db.name()).await?;
    let minds = "Detlef minds our hut in winter";
    let told = [
        (3, "codex/hut", "user", minds),
        (5, "codex/changed", "user", "Detlef is ill"),
    ];
    home.say("current", &told).await?;

    let (texts, answer) = home.recall_own().await?;
    assert_eq!(texts, ["Detlef is ill", minds]);
    assert_eq!(answer["conversations"]["has_more"], false, "{answer}");

    // More forks of the talk than one shown turn is read for: the second read
    // meets the last one's copy first. Each of them goes on by itself.
    for fork in ["one", "two", "three", "four", "five"] {
        let (talk, says) = (format!("codex/{fork}"), format!("Detlef has key {fork}"));
        home.say(
            "current",
            &[(3, &talk, "user", minds), (4, &talk, "user", &says)],
        )
        .await?;
    }
    let (texts, answer) = home.recall_own().await?;
    assert_eq!(texts, ["Detlef is ill", minds], "{answer}");
    assert_eq!(answer["conversations"]["has_more"], true, "{answer}");
    assert_eq!(answer["degraded_to_lexical"], false, "{answer}");

    home.own.refuses_talks.store(true, Ordering::SeqCst);
    let (texts, answer) = home.recall_own().await?;
    assert_eq!(texts, [minds], "{answer}");
    assert_eq!(answer["degraded_to_lexical"], true, "{answer}");
    home.fixture.shutdown().await;
    Ok(())
}
