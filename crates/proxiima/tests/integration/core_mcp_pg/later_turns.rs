//! What was said or noted later on the matter a recall found.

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

impl Home {
    /// Notes in one of the caller's spaces, each on a day of March.
    async fn note(&self, space: &str, notes: &[(u8, &str)]) -> TestResult {
        for (day, body) in notes {
            let note = json!({"space": space, "title": "note", "body": body,
                "observed_at": format!("2026-03-0{day}T09:00:00Z")});
            self.call("core_remember", note).await?;
        }
        let engine = self.fixture.built.host().engine();
        engine.drain_embedding_jobs(20).await?;
        Ok(())
    }

    /// The notes that a recall with these arguments shows for the question.
    async fn recall_notes(&self, args: Value) -> TestResult<(Vec<String>, Value)> {
        let mut args = args;
        args["query"] = QUESTION.into();
        let answer = self.call("core_recall", args).await?;
        let sketches = answer["sketches"].as_array().ok_or("sketches")?;
        let body = |sketch: &Value| {
            let text = sketch["text"].as_str().or(sketch["sketch"].as_str());
            text.map(str::to_owned)
        };
        let shown = sketches.iter().map(body).collect::<Option<_>>();
        Ok((shown.ok_or("a sketch says nothing")?, answer))
    }
}

/// A note that changes a matter may share no word with the question about it,
/// only with the note it changes. The nearest two that were observed after the
/// best one take the last places, whenever they were written.
#[tokio::test]
async fn a_recall_shows_what_was_noted_later_on_the_matter_it_found() -> TestResult {
    let split_db = clone_split_core_db("proxiima_later_notes").await?;
    let home = Home::boot(split_db.name()).await?;
    let best = "Detlef minds our hut in winter";
    let own = [
        (8, "Detlef and Edda sold a boat on a lake"),
        (6, "Detlef is ill, Edda has a key"),
        (7, "Detlef moved away"),
        (5, best),
        (4, "Detlef has a good key"),
        (2, "our hut in the snow"),
        (1, "our hut is cold in winter"),
        (3, "in winter we ski"),
    ];
    home.note("current", &own).await?;

    let mine = |limit: u32| json!({"limit": limit, "space": "current"});
    let mut before = home.own.texts().len();
    let mut asked = || {
        let texts = home.own.texts().split_off(before);
        before += texts.len();
        texts
    };

    let (shown, answer) = home.recall_notes(mine(4)).await?;
    let cold = "our hut is cold in winter";
    let (moved, ill) = ("Detlef moved away", "Detlef is ill, Edda has a key");
    assert_eq!(shown, [best, cold, moved, ill]);
    assert_eq!(answer["degraded_to_lexical"], false, "{answer}");
    assert_eq!(asked(), [QUESTION, &format!("{QUESTION}\nnote {best}")]);

    // One place is the best note's: nothing newer is asked for.
    let (shown, _) = home.recall_notes(mine(1)).await?;
    assert_eq!(shown, [best]);
    assert_eq!(asked(), [QUESTION]);

    // Over both spaces the best note is the group's. Its words go to the group's
    // provider alone, to the one that holds when they are asked.
    let theirs = [(5, "who minds our hut in winter: Falk"), (6, "Falk is ill")];
    home.note(&home.fixture.shared_space, &theirs).await?;
    let (group, next) = (home.group.texts().len(), SharedWords::new("group"));
    *home.group.hands_over.lock().expect("next") = Some(HandOver {
        router: home.fixture.router.clone(),
        owner: home.fixture.shared,
        next: next.clone(),
    });
    let (shown, _) = home.recall_notes(json!({"limit": 2})).await?;
    assert_eq!(shown, theirs.map(|(_, body)| body));
    assert_eq!(asked(), [QUESTION]);
    assert_eq!(home.group.texts()[group..], [QUESTION]);
    let words = format!("{QUESTION}\nnote {}", theirs[0].1);
    assert_eq!(next.texts(), [words]);

    // Where the note's words cannot be asked, the matches keep every place.
    home.own.refuses_talks.store(true, Ordering::SeqCst);
    let (shown, answer) = home.recall_notes(mine(4)).await?;
    assert_eq!(
        shown,
        [best, cold, "in winter we ski", "our hut in the snow"]
    );
    assert_eq!(answer["degraded_to_lexical"], true, "{answer}");
    home.fixture.shutdown().await;
    Ok(())
}

/// A recall of Goals reads the Perspectives near the question for the Goals they
/// motivate, and shows none of them: it asks for no newer one.
#[tokio::test]
async fn a_recall_of_goals_asks_once() -> TestResult {
    let split_db = clone_split_core_db("proxiima_later_goals").await?;
    let home = Home::boot(split_db.name()).await?;
    let noted = json!({"space": "current", "title": "note", "body": "a door was left open"});
    let noted = home.call("core_remember", noted).await?;
    let claim = json!({"space": "current", "claim": "Detlef minds our hut in winter",
        "confidence": 70, "subjects": [noted["handle"]]});
    let stance = home.call("core_interpret", claim).await?;
    let goal = json!({"action": "set", "space": "current",
        "schema_id": "core/simple-text-v1", "title": "Buy a lock", "text": "Buy a lock",
        "body": {}, "evidence": [noted["handle"]],
        "motivated_by": [stance["handle"]]});
    home.call("core_goal", goal).await?;
    let engine = home.fixture.built.host().engine();
    engine.drain_embedding_jobs(20).await?;

    let before = home.own.texts().len();
    let (shown, answer) = home.recall_notes(json!({"kind": "Goal"})).await?;
    assert_eq!(shown, ["Buy a lock"], "{answer}");
    assert_eq!(home.own.texts()[before..], [QUESTION]);
    home.fixture.shutdown().await;
    Ok(())
}
