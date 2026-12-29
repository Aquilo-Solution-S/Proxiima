//! What was said or noted later on the matter a recall found.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use proxiima::RuntimeBuilder;
use proxiima_core::embedding::{BoundEmbeddingClient, EmbeddingClient, LlmError};
use proxiima_core::test_fixtures::TestEmbeddingRouter;
use proxiima_core::{EmbeddingRuntimePolicy, OwnerId};
use serde_json::{Value, json};
use tokio::sync::{Barrier, oneshot};

use super::super::turns_by_day::statements_of;
use super::{TwoOwnerFixture, call_test_model_tool, clone_split_core_db, read_test_model_resource};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// Texts are as near as the words they share.
#[derive(Debug)]
struct SharedWords {
    model: &'static str,
    texts: Mutex<Vec<String>>,
    /// Refuses a text of several lines, as a talk's words are, that holds this.
    refuses: Mutex<Option<&'static str>>,
    hands_over: Mutex<Option<HandOver>>,
    /// Told of the next text of several lines, which waits for the answer.
    halts: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
    /// Where texts of several lines wait for each other.
    meets: Mutex<Option<Arc<Barrier>>>,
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
            refuses: Mutex::default(),
            hands_over: Mutex::default(),
            halts: Mutex::default(),
            meets: Mutex::default(),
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
        let refused = *self.refuses.lock().expect("refuses");
        if text.contains('\n') && refused.is_some_and(|words| text.contains(words)) {
            return Err(LlmError::Retryable {
                status: None,
                retry_after: None,
                message: "refused".into(),
            });
        }
        let meets = self.meets.lock().expect("meets").clone();
        if let Some(meets) = meets.filter(|_| text.contains('\n')) {
            let both = tokio::time::timeout(Duration::from_secs(20), meets.wait()).await;
            both.expect("the other text is asked before this one is answered");
        }
        let halt = text
            .contains('\n')
            .then(|| self.halts.lock().expect("halts").take());
        if let Some((asked, go)) = halt.flatten() {
            asked.send(()).expect("somebody waits");
            go.await.expect("an answer");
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
pub(super) struct Home {
    pub(super) fixture: TwoOwnerFixture,
    own: Arc<SharedWords>,
    group: Arc<SharedWords>,
}

impl Home {
    pub(super) async fn boot(db_name: &str) -> TestResult<Self> {
        Self::boot_configured(db_name, |builder| builder).await
    }

    pub(super) async fn boot_configured(
        db_name: &str,
        configure: impl FnOnce(RuntimeBuilder) -> RuntimeBuilder,
    ) -> TestResult<Self> {
        let policy = EmbeddingRuntimePolicy::default();
        let fixture = TwoOwnerFixture::boot_configured(db_name, policy, configure).await?;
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

    pub(super) async fn call(&self, tool: &str, args: Value) -> TestResult<Value> {
        let home = &self.fixture;
        Ok(
            call_test_model_tool(&home.tools, home.authz.clone(), home.personal, tool, args)
                .await?,
        )
    }

    pub(super) async fn say(&self, space: &str, turns: &[Said<'_>]) -> TestResult {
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

    *home.own.refuses.lock().expect("refuses") = Some("");
    let (texts, answer) = home.recall_own().await?;
    assert_eq!(texts, [minds], "{answer}");
    assert_eq!(answer["degraded_to_lexical"], true, "{answer}");
    home.fixture.shutdown().await;
    Ok(())
}

/// An older turn names the nearest later one of another conversation. A turn means
/// what the lines around it mean too, and turns of two models are not compared.
#[tokio::test]
async fn an_older_turn_of_a_recall_names_the_later_one_near_to_it() -> TestResult {
    let split_db = clone_split_core_db("proxiima_said_later").await?;
    let home = Home::boot(split_db.name()).await?;
    let (minds, no_more) = (
        "Detlef minds our hut in winter",
        "Detlef minds our hut no more",
    );
    let own = [
        (2, "codex/hut", "user", minds),
        (3, "codex/boat", "user", "a boat needs paint"),
        (4, "codex/train", "user", "trains run late again"),
        (5, "codex/changed", "agent", no_more),
        (6, "codex/cake", "user", "Edda bakes"),
        (6, "codex/cake", "agent", "bread every Sunday, with seeds"),
        (7, "codex/oven", "user", "bread every Sunday, with nuts"),
    ];
    home.say("current", &own).await?;
    let theirs = "Detlef minds our hut in winter now";
    let group = [(8, "codex/group", "user", theirs)];
    home.say(&home.fixture.shared_space, &group).await?;

    let links = async || -> TestResult<(usize, Vec<[String; 3]>)> {
        let question = json!({"query": QUESTION, "limit": 12});
        let (shown, answer) = home.recall(question).await?;
        let turns = answer["conversations"]["turns"].as_array().ok_or("turns")?;
        let link = |turn: &Value| {
            let later = turn.get("said_later_near_this")?;
            let said = [&turn["sketch"], &later["line"], &later["said_at"]];
            Some(said.map(|text| text.as_str().expect("a text").to_owned()))
        };
        let mut links: Vec<_> = turns.iter().filter_map(link).collect();
        links.sort();
        Ok((shown.len(), links))
    };
    let named = |mut links: Vec<[&str; 3]>| {
        links.sort_unstable();
        let owned = |link: [&str; 3]| link.map(str::to_owned);
        links.into_iter().map(owned).collect::<Vec<_>>()
    };
    // "Edda bakes" has no word of the later turn, but the answer to it has.
    let ([bakes, seeds, nuts], sunday) = ([4, 5, 6].map(|n| own[n].3), "2026-03-07T09:00:00Z");
    let bread = [[bakes, nuts, sunday], [seeds, nuts, sunday]];
    let changed = [minds, no_more, "2026-03-05T09:00:00Z"];
    assert_eq!(
        links().await?,
        (8, named([&bread[..], &[changed]].concat()))
    );

    // A turn of another space is named too, where both are of one model.
    let provider = BoundEmbeddingClient::bind(home.own.clone())?;
    let router = &home.fixture.router;
    router.set_owner(home.fixture.shared, Some(provider));
    let again = "Detlef minds our hut in winter again";
    let group = [(9, "codex/changed", "user", again)];
    home.say(&home.fixture.shared_space, &group).await?;
    let changed = [minds, no_more].map(|turn| [turn, again, "2026-03-09T09:00:00Z"]);
    assert_eq!(links().await?, (9, named([bread, changed].concat())));

    // A turn that waits for its vector names none, whatever is said around it.
    let answer = "Detlef minds our hut";
    let own = [(1, "codex/asked", "agent", answer)];
    home.say("current", &own).await?;
    let asked = json!({"space": "current", "conversation_id": "codex/asked",
        "speaker": "user", "text": "and in winter", "observed_at": "2026-03-01T08:00:00Z"});
    home.call("core_record_utterance", asked).await?;
    let answered = [answer, minds, "2026-03-02T09:00:00Z"];
    let all = [&bread[..], &changed, &[answered]].concat();
    assert_eq!(links().await?, (11, named(all)));
    home.fixture.shutdown().await;
    Ok(())
}

/// The recall shows the two nearest of the later turns that its own turns name, though
/// they share no word with the question. Another one is named by the handle that reads it.
#[tokio::test]
async fn a_recall_shows_the_nearest_later_turns_its_turns_name() -> TestResult {
    let split_db = clone_split_core_db("proxiima_named_turns").await?;
    let home = Home::boot(split_db.name()).await?;
    let boat = "who paints a boat in winter";
    let [bread, skis, paints] = [
        "Edda bakes bread alone",
        "Falk skis here",
        "Rita paints a boat",
    ];
    let own = [
        (2, "codex/hut", "user", "Detlef minds our hut in winter"),
        (3, "codex/bread", "user", "Edda bakes bread in winter"),
        (4, "codex/boat", "user", boat),
        (4, "codex/skis", "user", "in winter Falk skis here"),
        (5, "codex/cold", "user", "our hut in winter"),
        (6, "codex/who", "user", "who minds our hut"),
        // Near to the best match, they take the places for such turns.
        (7, "codex/fire", "user", "a hut burned"),
        (8, "codex/old", "user", "old hut"),
        (9, "codex/alone", "user", bread),
        (9, "codex/here", "user", skis),
        (9, "codex/paints", "user", paints),
    ];
    home.say("current", &own).await?;

    let question = json!({"query": QUESTION, "limit": 6, "space": "current"});
    let (shown, answer) = home.recall(question).await?;
    assert_eq!(shown.len(), 6 + 2 + 2, "{answer}");
    let held = [bread, skis, paints].map(|text| shown.iter().any(|turn| turn == text));
    assert_eq!(held, [true, true, false], "{answer}");
    let turns = answer["conversations"]["turns"].as_array().ok_or("turns")?;
    let boat = turns.iter().find(|turn| turn["sketch"] == boat);
    let later = &boat.ok_or("the boat")?["said_later_near_this"];
    assert_eq!(later["line"], paints, "{answer}");
    let of = &home.fixture;
    let handle = later["handle"].as_str().ok_or("a handle")?;
    let uri = format!("proxiima://memories?ids={handle}");
    let read = read_test_model_resource(&of.tools, of.authz.clone(), of.personal, &uri).await?;
    assert_eq!(read["memories"][0]["payload"]["text"], paints, "{read}");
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
        (9, "our hut is cold in winter"),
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
    let words = |note: &str| format!("{QUESTION}\nnote {note}");
    // The two follow-up questions are asked at once, in any order.
    let mut now = asked();
    now[1..].sort();
    assert_eq!(now, [QUESTION, &words(best), &words(cold)]);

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

    // Where one of the two notes' words cannot be asked, the matches keep every
    // place, though the best one's would find two.
    *home.own.refuses.lock().expect("refuses") = Some(cold);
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
/// motivate, and shows none of them: it asks for none that belongs to the best.
#[tokio::test]
async fn a_recall_of_goals_asks_once() -> TestResult {
    let split_db = clone_split_core_db("proxiima_later_goals").await?;
    let home = Home::boot(split_db.name()).await?;
    let noted = json!({"space": "current", "title": "note", "body": "a door was left open"});
    let noted = home.call("core_remember", noted).await?;
    let stances = [
        ("Detlef minds our hut in winter", "Buy a lock"),
        ("our boat needs paint", "Buy a brush"),
    ];
    for (claim, goal) in stances {
        let claim = json!({"space": "current", "claim": claim, "confidence": 70,
            "subjects": [noted["handle"]]});
        let stance = home.call("core_interpret", claim).await?;
        let goal = json!({"action": "set", "space": "current",
            "schema_id": "core/simple-text-v1", "title": goal, "text": goal, "body": {},
            "evidence": [noted["handle"]], "motivated_by": [stance["handle"]]});
        home.call("core_goal", goal).await?;
    }
    let engine = home.fixture.built.host().engine();
    engine.drain_embedding_jobs(20).await?;

    let statements = async |question: &str| -> TestResult<usize> {
        let [own, group] = [&home.own, &home.group].map(|provider| provider.texts().len());
        let recall = home.call("core_recall", json!({"query": question, "kind": "Goal"}));
        let (answer, sent) = statements_of(recall).await;
        let answer = answer?;
        let goals = answer["sketches"].as_array().ok_or("sketches")?;
        assert!(goals.iter().all(|goal| goal["kind"] == "Goal"), "{answer}");
        let mut titles: Vec<_> = goals
            .iter()
            .filter_map(|goal| goal["sketch"].as_str())
            .collect();
        titles.sort_unstable();
        assert_eq!(titles, ["Buy a brush", "Buy a lock"], "{answer}");
        assert_eq!(answer["degraded_to_lexical"], false, "{answer}");
        // The group's own provider is asked for the Goals of its space.
        assert_eq!(home.own.texts()[own..], [question]);
        assert_eq!(home.group.texts()[group..], [question]);
        Ok(sent)
    };
    let best_names_somebody = statements(QUESTION).await?;
    let best_names_nobody = statements("what does our boat need").await?;
    assert!(best_names_nobody > 0, "the statements are counted");
    assert_eq!(best_names_somebody, best_names_nobody);

    // Of the group's space only the Goals are asked, so their search alone fails.
    *home.group.refuses.lock().expect("refuses") = Some("boat");
    let asked = json!({"query": "what does\nour boat need", "kind": "Goal"});
    let answer = home.call("core_recall", asked).await?;
    assert_eq!(answer["degraded_to_lexical"], true, "{answer}");
    home.fixture.shutdown().await;
    Ok(())
}

/// Who the best note names, another note says more about, of any day and in any
/// space of the recall. It shares no word with the question, and finding it asks
/// no provider.
#[tokio::test]
async fn a_recall_shows_what_shares_a_name_with_the_best_note() -> TestResult {
    let split_db = clone_split_core_db("proxiima_same_names").await?;
    let home = Home::boot(split_db.name()).await?;
    let provider = BoundEmbeddingClient::bind(home.own.clone())?;
    let router = &home.fixture.router;
    router.set_owner(home.fixture.shared, Some(provider));
    let best = "Detlef minds our hut in winter";
    let own = [
        (9, best),
        (1, "Detlef reads letters alone"),
        (2, "our car"),
        (3, "our cat"),
        (4, "an old hut"),
        (5, "a hut burned"),
        (6, "in may"),
        (7, "in june"),
        (8, "a winter coat"),
    ];
    home.note("current", &own).await?;
    let group = &home.fixture.shared_space;
    home.note(group, &[(1, "the Detlefsens moved")]).await?;
    let names = |shown: &[String]| {
        let mut names: Vec<_> = shown
            .iter()
            .filter(|note| note.contains("Detlef"))
            .cloned()
            .collect();
        names.sort();
        names
    };
    let [alone, minds] = ["Detlef reads letters alone", best].map(str::to_owned);

    let before = home.own.texts().len();
    let (shown, answer) = home
        .recall_notes(json!({"limit": 8, "space": "current"}))
        .await?;
    assert_eq!((shown.len(), &shown[0]), (8, &minds), "{answer}");
    assert_eq!(names(&shown), [minds.clone(), alone.clone()], "{answer}");
    let later = format!("{QUESTION}\nnote {best}");
    let asked = home.own.texts().split_off(before);
    assert_eq!(
        (asked.len(), &*asked[0]),
        (3, QUESTION),
        "none for the name"
    );
    assert!(asked[1..].contains(&later), "{asked:?}");
    let follow_up = format!("{QUESTION}\nnote ");
    let follows = asked[1..].iter().all(|text| text.starts_with(&follow_up));
    assert!(follows, "of the first two matches: {asked:?}");

    // A piece of a longer word is no name.
    let (shown, answer) = home.recall_notes(json!({"limit": 8})).await?;
    assert_eq!(names(&shown), [minds.clone(), alone.clone()], "{answer}");
    let theirs = "Detlef has no telephone";
    home.note(group, &[(1, theirs)]).await?;
    let (shown, answer) = home.recall_notes(json!({"limit": 8})).await?;
    assert_eq!(names(&shown), [theirs, &minds, &alone], "{answer}");

    // Half of four places are for newer notes, none is left for a name.
    let (shown, answer) = home.recall_notes(json!({"limit": 4})).await?;
    assert_eq!(names(&shown), [&*minds], "{answer}");

    // The names of a note need no vectors.
    for owner in [home.fixture.personal, home.fixture.shared] {
        router.set_owner(owner, None);
    }
    let (shown, answer) = home.recall_notes(json!({"limit": 8})).await?;
    assert_eq!(answer["degraded_to_lexical"], true, "{answer}");
    assert_eq!(names(&shown), [theirs, &minds, &alone], "{answer}");
    home.fixture.shutdown().await;
    Ok(())
}

/// A note superseded while the recall runs is found in its first version by the
/// question and in its second by the best note's words. It stands once.
#[tokio::test]
async fn a_note_superseded_during_a_recall_stands_once() -> TestResult {
    let split_db = clone_split_core_db("proxiima_later_version").await?;
    let home = Home::boot(split_db.name()).await?;
    let own = [
        (1, "Detlef minds our hut in winter"),
        (3, "in winter we ski"),
        (4, "our car"),
        (5, "our cat"),
        (6, "in may"),
    ];
    home.note("current", &own).await?;
    let first = json!({"space": "current", "title": "note", "body": "Detlef has our hut key",
        "observed_at": "2026-03-02T09:00:00Z"});
    let first = home.call("core_remember", first).await?;
    let engine = home.fixture.built.host().engine();
    engine.drain_embedding_jobs(20).await?;

    let ((asked, is_asked), (go, goes)) = (oneshot::channel(), oneshot::channel());
    *home.own.halts.lock().expect("halts") = Some((asked, goes));
    let supersede = async {
        is_asked.await?;
        let second = json!({"space": "current", "title": "note",
            "body": "Detlef minds the hut key", "observed_at": "2026-03-07T09:00:00Z",
            "supersedes": first["handle"], "idempotency_key": "second"});
        let second = home.call("core_remember", second).await?;
        engine.drain_embedding_jobs(20).await?;
        let near = json!({"query": "Detlef minds the hut key", "mode": "semantic", "limit": 1});
        let near = home.call("core_search_memories", near).await?;
        assert_eq!(
            near["memories"][0]["memory"], second["handle"],
            "by its vector"
        );
        go.send(()).map_err(|()| "the recall is gone")?;
        TestResult::Ok(())
    };
    let args = json!({"limit": 6, "space": "current"});
    let recall = async {
        let recalled = home.recall_notes(args).await;
        // A recall that asks nothing more would leave the other side waiting.
        drop(home.own.halts.lock().expect("halts").take());
        recalled
    };
    let (recalled, superseded) = tokio::join!(recall, supersede);
    superseded?;
    let (shown, answer) = recalled?;
    assert_eq!(answer["degraded_to_lexical"], false, "{answer}");
    let keys = shown.iter().filter(|note| note.contains("key"));
    assert_eq!(
        keys.collect::<Vec<_>>(),
        ["Detlef has our hut key"],
        "{answer}"
    );
    home.fixture.shutdown().await;
    Ok(())
}

/// The best match need not be the note on the matter. What is newer than the
/// second one alone, and near to it, takes a place too: the nearest of both stand
/// in one order. The two are asked for at once.
#[tokio::test]
async fn a_recall_looks_for_newer_notes_of_the_first_two_matches() -> TestResult {
    let split_db = clone_split_core_db("proxiima_later_of_two").await?;
    let home = Home::boot(split_db.name()).await?;
    let stove = "our hut in winter: who minds the stove";
    let edda = "our hut in winter: Edda feeds Bello and Rex";
    let no_more = "Edda feeds Bello and Rex no more";
    let smoke = "the stove smokes: who minds the smoke";
    let own = [
        (6, stove),
        (4, edda),
        (5, no_more),
        (7, smoke),
        // The next of the best one's, and the next of the second one's.
        (8, "a stove is sold"),
        (9, "Bello and Rex sleep"),
    ];
    home.note("current", &own).await?;
    *home.own.meets.lock().expect("meets") = Some(Arc::new(Barrier::new(2)));
    let args = json!({"limit": 4, "space": "current"});
    let (shown, answer) = home.recall_notes(args).await?;
    assert_eq!(shown, [stove, edda, smoke, no_more], "{answer}");
    assert_eq!(answer["degraded_to_lexical"], false, "{answer}");
    home.fixture.shutdown().await;
    Ok(())
}
