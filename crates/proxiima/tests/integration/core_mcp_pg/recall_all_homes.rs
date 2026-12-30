//! One recall asks every home the caller can read, each by its own recall.

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use futures::future::BoxFuture;
use proxiima::host::{
    OtherStores, OtherStoresError, ReadAt, RecallOutput, RemoteRead, RemoteRecall, RemoteSearch,
    RemoteSearchResult, StoreCaller, StoreInfo,
};
use proxiima::{BuiltProxiima, CoreMcpError, Proxiima};
use proxiima_core::embedding::{BoundEmbeddingClient, EmbeddingClient, LlmError};
use proxiima_core::test_fixtures::TestEmbeddingRouter;
use proxiima_core::{OwnerId, Role, UserId};
use proxiima_pg_testkit::SplitRoleDb;
use serde_json::{Value, json};
use tokio::sync::Barrier;
use uuid::Uuid;

use super::{AgentMemoryApp, call_test_model_tool, space_authz, stored};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// A home's embedding model, which writes down what it reads.
#[derive(Debug)]
struct Reads {
    model: &'static str,
    texts: Mutex<Vec<String>>,
    /// The next text is embedded once the other home was asked as well.
    meets: Mutex<Option<Arc<Barrier>>>,
}

#[async_trait::async_trait]
impl EmbeddingClient for Reads {
    async fn embed(&self, text: &str) -> Result<Vec<f32>, LlmError> {
        self.texts.lock().expect("texts").push(text.to_owned());
        let meets = self.meets.lock().expect("meets").take();
        if let Some(meets) = meets {
            meets.wait().await;
        }
        let mut vector = vec![0.0; self.dim()];
        vector[0] = 1.0;
        Ok(vector)
    }

    fn model_id(&self) -> &str {
        self.model
    }

    fn dim(&self) -> usize {
        768
    }
}

/// A person's own space in one home.
struct Home {
    built: BuiltProxiima,
    person: OwnerId,
    authz: super::ResolvedAuthz,
    model: Arc<Reads>,
    next_door: Arc<NextDoor>,
    _db: SplitRoleDb,
}

impl Home {
    async fn boot(number: u16, model: &'static str) -> TestResult<Arc<Self>> {
        // Migrated here: a template clone holds store number 0.
        let db = SplitRoleDb::create("proxiima_recall_homes", &[]).await?;
        let person = OwnerId::from(UserId::new(Uuid::now_v7()));
        let model = Arc::new(Reads {
            model,
            texts: Mutex::default(),
            meets: Mutex::default(),
        });
        let router = Arc::new(TestEmbeddingRouter::default());
        router.set_default(BoundEmbeddingClient::bind(model.clone())?);
        let next_door = Arc::new(NextDoor::default());
        let app = Proxiima::<AgentMemoryApp>::app().configure(|b| {
            b.database_url(db.runtime_url())
                .platform_database_url(db.platform_url())
                .store_number(number)
                .owner(person)
                .embedding_router(router)
                .served_surface(proxiima_core::ServedSurface::All)
                .other_stores(next_door.clone())
        });
        app.storage().migrate().await?;
        let built = app.build().await?;
        let authz = space_authz(person, vec![person], Role::admin());
        let authz = stored(db.name(), authz).await?;
        Ok(Arc::new(Self {
            built,
            person,
            authz,
            model,
            next_door,
            _db: db,
        }))
    }

    async fn call(&self, tool: &str, args: Value) -> Result<Value, CoreMcpError> {
        let tools = self.built.host().core_mcp_tools();
        call_test_model_tool(&tools, self.authz.clone(), self.person, tool, args).await
    }

    async fn recall(&self, args: Value) -> TestResult<RecallOutput> {
        Ok(serde_json::from_value(
            self.call("core_recall", args).await?,
        )?)
    }

    async fn remember(&self, title: &str, body: &str) -> TestResult<String> {
        let note = json!({"title": title, "body": body});
        let noted = self.call("core_remember", note).await?;
        Ok(noted["handle"].as_str().ok_or("a handle")?.to_owned())
    }

    async fn embedded(&self) -> TestResult {
        self.built.host().engine().drain_embedding_jobs(100).await?;
        self.model.texts.lock().expect("texts").clear();
        Ok(())
    }

    fn texts(&self) -> Vec<String> {
        std::mem::take(&mut self.model.texts.lock().expect("texts"))
    }
}

/// The way from one home to the other, which writes down each recall it passes
/// on and for whom. An unanswered one waits for ever.
#[derive(Default)]
struct NextDoor {
    home: OnceLock<(u16, std::sync::Weak<Home>)>,
    asked: Mutex<Vec<(OwnerId, RemoteRecall)>>,
    /// The next recall is passed on once this home embeds a text as well.
    meets: Mutex<Option<Arc<Barrier>>>,
    silent: std::sync::atomic::AtomicBool,
}

impl NextDoor {
    fn asked(&self) -> Vec<(OwnerId, RemoteRecall)> {
        std::mem::take(&mut self.asked.lock().expect("asked"))
    }
}

impl OtherStores for NextDoor {
    fn stores<'a>(
        &'a self,
        _caller: StoreCaller<'a>,
    ) -> BoxFuture<'a, Result<Vec<StoreInfo>, OtherStoresError>> {
        let stores = self.home.get().map(|(number, _)| StoreInfo {
            number: *number,
            name: "next door".into(),
            description: "The home next door".into(),
            schema_ids: Vec::new(),
        });
        Box::pin(async { Ok(stores.into_iter().collect()) })
    }

    fn search<'a>(
        &'a self,
        _caller: StoreCaller<'a>,
        _store: u16,
        _args: &'a RemoteSearch,
    ) -> BoxFuture<'a, Result<RemoteSearchResult, OtherStoresError>> {
        Box::pin(async { Err(OtherStoresError::UnsupportedSearch("recall only".into())) })
    }

    fn recall<'a>(
        &'a self,
        caller: StoreCaller<'a>,
        store: u16,
        asked: &'a RemoteRecall,
    ) -> BoxFuture<'a, Result<RecallOutput, OtherStoresError>> {
        Box::pin(async move {
            let asked_for = (caller.owner, asked.clone());
            self.asked.lock().expect("asked").push(asked_for);
            let meets = self.meets.lock().expect("meets").take();
            if let Some(meets) = meets {
                meets.wait().await;
            }
            if self.silent.load(std::sync::atomic::Ordering::Relaxed) {
                futures::future::pending::<()>().await;
            }
            let home = self.home.get().and_then(|(_, home)| home.upgrade());
            let home = home.ok_or(OtherStoresError::UnknownStore(store))?;
            let args = json!({"query": asked.query, "other_words": asked.other_words,
                "kind": asked.kind, "limit": asked.limit, "stores": [store]});
            let down = |error: Box<dyn std::error::Error>| {
                OtherStoresError::Unavailable(error.to_string())
            };
            home.recall(args).await.map_err(down)
        })
    }

    fn read<'a>(
        &'a self,
        _caller: StoreCaller<'a>,
        _id: Uuid,
        _at: ReadAt,
    ) -> BoxFuture<'a, Result<RemoteRead, OtherStoresError>> {
        Box::pin(async { Ok(RemoteRead::NotFound) })
    }
}

/// Two homes of one person, each of which can ask the other.
async fn two_homes() -> TestResult<[Arc<Home>; 2]> {
    let homes = [
        Home::boot(0, "model-a").await?,
        Home::boot(1, "model-b").await?,
    ];
    for (number, home) in [(1, 0), (0, 1)] {
        let other = Arc::downgrade(&homes[usize::from(number)]);
        let way = homes[home].next_door.home.set((number, other));
        way.map_err(|_| "each home has one neighbour")?;
    }
    Ok(homes)
}

async fn shutdown(homes: [Arc<Home>; 2]) {
    for home in homes {
        let home = Arc::into_inner(home).expect("nobody asks any more");
        home.built.shutdown().await;
    }
}

/// What a recall shows, by store and title, in its order.
fn shown(recalled: &RecallOutput) -> Vec<(Option<u16>, &str)> {
    let title = |sketch: &str| sketch.lines().next().map(str::len).unwrap_or_default();
    let sketches = recalled.sketches.iter();
    let shown = sketches.map(|found| (found.store, &found.sketch[..title(&found.sketch)]));
    shown.collect()
}

fn assert_two_home_items(
    both: &RecallOutput,
    ours: &str,
    theirs: &str,
    local_goal_series: &str,
    remote_goal_series: &str,
    remote_turn: &str,
) -> TestResult {
    let found = shown(both);
    assert_eq!(found[0], (None, "the boathouse roof leaks"));
    assert_eq!(found[1], (Some(1), "Orrin repairs the roof"));
    assert_eq!(found[2], (None, "Water the plants"));
    assert_eq!(found[3], (Some(1), "Repair the boathouse roof"));
    assert_eq!(found.len(), 4, "{found:?}");
    assert_eq!(both.sketches[0].kind, proxiima_core::EntityKind::Fact);
    assert_eq!(
        both.sketches[0].uri.as_deref(),
        Some(format!("proxiima://memory/{ours}").as_str())
    );
    assert_eq!(both.sketches[0].read_at_store, None);
    assert_eq!(both.sketches[1].handle, theirs);
    assert_eq!(both.sketches[1].kind, proxiima_core::EntityKind::Fact);
    assert_eq!(
        both.sketches[1].uri.as_deref(),
        Some(format!("proxiima://memory/{theirs}").as_str())
    );
    assert_eq!(both.sketches[1].read_at_store, None);
    assert_eq!(both.sketches[2].kind, proxiima_core::EntityKind::Goal);
    assert_eq!(
        both.sketches[2].uri.as_deref(),
        Some(format!("proxiima://goal/{local_goal_series}").as_str())
    );
    assert_eq!(both.sketches[2].read_at_store, None);
    assert_eq!(both.sketches[3].kind, proxiima_core::EntityKind::Goal);
    assert_eq!(both.sketches[3].uri, None, "remote Goals have no local URI");
    assert_eq!(
        both.sketches[3].read_at_store.as_deref(),
        Some(format!("Read at store 1: proxiima://goal/{remote_goal_series}").as_str())
    );
    assert!(both.sketches[3].state.is_some(), "{:?}", both.sketches[3]);
    assert_eq!(both.unanswered, Some(Vec::new()));
    let turns = &both.conversations.as_ref().ok_or("conversations")?.turns;
    let said: Vec<_> = turns
        .iter()
        .map(|turn| (turn.store, turn.sketch.as_str()))
        .collect();
    assert_eq!(said, [(Some(1), "The boathouse roof can wait until May")]);
    assert_eq!(turns[0].kind, proxiima_core::EntityKind::Fact);
    assert_eq!(
        turns[0].uri.as_deref(),
        Some(format!("proxiima://memory/{remote_turn}").as_str())
    );
    Ok(())
}

/// The question goes to both homes at once, and each embeds it with its own
/// model. What the other one finds stands among the matches here by rank and says
/// where it is: memories, Goals with their state, and turns. Nobody asks in a
/// circle.
#[tokio::test]
async fn a_recall_asks_every_home_by_its_own_recall() -> TestResult {
    let homes = two_homes().await?;
    let [here, there] = &homes;
    let ours = here
        .remember("the boathouse roof leaks", "since the storm")
        .await?;
    let theirs = there
        .remember("Orrin repairs the roof", "of the boathouse")
        .await?;
    let mut local_goal_series = String::new();
    let mut remote_goal_series = String::new();
    for (home, title) in [
        (here, "Water the plants"),
        (there, "Repair the boathouse roof"),
    ] {
        let goal = json!({"action": "set", "schema_id": "core/simple-text-v1", "title": title,
            "text": "Before winter"});
        let set = home.call("core_goal", goal).await?;
        let series = set["goal_handle"].as_str().ok_or("goal_handle")?.to_owned();
        if Arc::ptr_eq(home, here) {
            local_goal_series = series;
        } else {
            remote_goal_series = series;
        }
    }
    let turn = json!({"idempotency_key": "one", "conversation_id": "codex/one",
        "speaker": "user", "text": "The boathouse roof can wait until May",
        "observed_at": "2026-01-01T00:00:00Z"});
    let remote_turn = there.call("core_record_utterance", turn).await?["handle"]
        .as_str()
        .ok_or("turn handle")?
        .to_owned();
    for home in &homes {
        home.embedded().await?;
    }

    let question = "boathouse roof";
    let meets = Arc::new(Barrier::new(2));
    *here.model.meets.lock().expect("meets") = Some(meets.clone());
    *here.next_door.meets.lock().expect("meets") = Some(meets);
    let other_words = "who mends the leak";
    let both = here.recall(json!({"query": question, "other_words": other_words}));
    let both = tokio::time::timeout(Duration::from_secs(20), both).await??;
    assert_two_home_items(
        &both,
        &ours,
        &theirs,
        &local_goal_series,
        &remote_goal_series,
        &remote_turn,
    )?;
    for home in &homes {
        let texts = home.texts();
        for words in [question, other_words] {
            assert!(texts.iter().any(|text| text.contains(words)), "{texts:?}");
        }
    }
    let asked = RemoteRecall {
        query: question.into(),
        other_words: Some(other_words.into()),
        kind: None,
        limit: 8,
    };
    assert_eq!(here.next_door.asked(), [(here.person, asked)]);
    assert_eq!(there.next_door.asked(), [], "nobody asks in a circle");

    // A Goal of the other home cannot be set right here.
    for (asked, expected, a_goal_here) in [
        (json!({"stores": [0]}), vec![None, None], true),
        (json!({"space": "current"}), vec![None, None], true),
        (json!({"stores": [1]}), vec![Some(1), Some(1)], false),
        (json!({"kind": "Goal"}), vec![None, Some(1)], true),
        (
            json!({"stores": [1], "subjects": [ours]}),
            vec![None, Some(1), Some(1)],
            false,
        ),
    ] {
        let mut args = asked.clone();
        args["query"] = json!(question);
        let recalled = here.recall(args).await?;
        let stores = shown(&recalled).into_iter().map(|(store, _)| store);
        assert_eq!(stores.collect::<Vec<_>>(), expected, "{asked}");
        let left = recalled.before_you_answer.unwrap_or_default();
        assert_eq!(left.contains("A Goal above"), a_goal_here, "{asked}");
    }
    for asked in [
        json!({"space": "current"}),
        json!({"query": null, "subjects": [theirs]}),
    ] {
        let mut args = json!({"query": question, "stores": [1]});
        let named = asked.as_object().ok_or("an object")?.clone();
        args.as_object_mut().ok_or("an object")?.extend(named);
        let refused = here.recall(args).await.expect_err("asks this store alone");
        assert!(refused.to_string().contains("stores: [0]"), "{refused}");
    }
    shutdown(homes).await;
    Ok(())
}

/// A home that does not answer costs its own hits alone, and the recall names it.
#[tokio::test]
async fn a_recall_names_the_home_that_does_not_answer() -> TestResult {
    let homes = two_homes().await?;
    let [here, there] = &homes;
    here.remember("the boathouse roof leaks", "since the storm")
        .await?;
    there
        .remember("Orrin repairs the roof", "of the boathouse")
        .await?;
    let silent = &here.next_door.silent;
    silent.store(true, std::sync::atomic::Ordering::Relaxed);
    let asked = here.recall(json!({"query": "boathouse roof"}));
    let recalled = tokio::time::timeout(Duration::from_secs(20), asked).await??;
    assert_eq!(shown(&recalled), [(None, "the boathouse roof leaks")]);
    let unanswered = recalled.unanswered.ok_or("unanswered")?;
    let silent: Vec<_> = unanswered.iter().map(|silent| silent.store).collect();
    assert_eq!(silent, [1]);
    shutdown(homes).await;
    Ok(())
}
