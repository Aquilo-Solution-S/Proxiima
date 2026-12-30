//! `if_head`: a revision that is admitted only while the version it names is
//! the head of its series. Two writers at once are in `derived_supersession_pg`.

use proxiima::{BuiltProxiima, CoreMcpError, CoreMcpTools, Proxiima, testkit::SplitRoleDb};
use proxiima_core::{OwnerId, Role, ToolErrorKind, UserId};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::split_core_db::clone_split_core_db;
use super::{AgentMemoryApp, AuthzContext, call_test_model_tool, db_url, space_authz};

/// Every tool input that takes `supersedes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Surface {
    Remember,
    Derive,
    Interpret,
    EpisodeRemember,
    EpisodeDerive,
}

const SURFACES: [Surface; 5] = [
    Surface::Remember,
    Surface::Derive,
    Surface::Interpret,
    Surface::EpisodeRemember,
    Surface::EpisodeDerive,
];

struct Fixture {
    built: BuiltProxiima,
    tools: CoreMcpTools,
    authz: AuthzContext,
    owner: OwnerId,
    /// The Fact every derived version of a test is made from.
    source: String,
    admin: PgPool,
    _db: SplitRoleDb,
}

impl Fixture {
    async fn new(prefix: &str) -> Self {
        let db = clone_split_core_db(prefix)
            .await
            .expect("PG required for tests");
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(db.runtime_url().to_owned())
                    .store_number(0)
                    .platform_database_url(db.platform_url().to_owned())
                    .owner(owner)
                    .served_surface(proxiima_core::ServedSurface::All)
            })
            .build()
            .await
            .expect("the host boots");
        let mut fixture = Self {
            tools: built.host().core_mcp_tools(),
            authz: space_authz(owner, vec![owner], Role::admin()),
            owner,
            source: String::new(),
            admin: PgPool::connect(&db_url(db.name()))
                .await
                .expect("admin pool"),
            built,
            _db: db,
        };
        let source = json!({"title": "source", "body": "source", "tags": []});
        fixture.source = text(&fixture.admit("core_remember", source).await["handle"]);
        fixture
    }

    async fn call(&self, tool: &str, args: Value) -> Result<Value, CoreMcpError> {
        call_test_model_tool(&self.tools, self.authz.clone(), self.owner, tool, args).await
    }

    async fn admit(&self, tool: &str, args: Value) -> Value {
        self.call(tool, args.clone())
            .await
            .unwrap_or_else(|err| panic!("{tool} {args}: {err}"))
    }

    /// Write `body` through `surface`; `revises` adds `supersedes` and `if_head`.
    async fn write(
        &self,
        surface: Surface,
        body: &str,
        revises: Option<(&str, Value)>,
    ) -> Result<Written, CoreMcpError> {
        let mut item = match surface {
            Surface::Remember | Surface::EpisodeRemember => {
                json!({"title": body, "body": body, "idempotency_key": body})
            }
            Surface::Derive | Surface::EpisodeDerive => json!({
                "title": body, "body": body, "idempotency_key": body,
                "source_handles": [self.source],
            }),
            Surface::Interpret => json!({"claim": body, "subjects": [self.source]}),
        };
        if let Some((prior, if_head)) = revises {
            item["supersedes"] = json!(prior);
            if !if_head.is_null() {
                item["if_head"] = if_head;
            }
        }
        match surface {
            Surface::Remember => self.call("core_remember", item).await.map(Written::from),
            Surface::Derive => {
                item["kind"] = json!("Abstraction");
                self.call("core_derive", item).await.map(Written::from)
            }
            Surface::Interpret => self.call("core_interpret", item).await.map(Written::from),
            Surface::EpisodeRemember => self
                .call("core_episode_commit", json!({"remember": [item]}))
                .await
                .map(|answer| Written::episode(&answer, &answer["remembered"][0])),
            Surface::EpisodeDerive => self
                .call("core_episode_commit", json!({"derive": item}))
                .await
                .map(|answer| Written::episode(&answer, &answer["derived"])),
        }
    }

    /// Versions 1 and 2 of a series, the second revising the first.
    async fn two_versions(&self, surface: Surface) -> [String; 2] {
        let first = self
            .write(surface, &format!("{surface:?} v1"), None)
            .await
            .expect("version 1");
        let second = self
            .write(
                surface,
                &format!("{surface:?} v2"),
                Some((&first.handle, Value::Null)),
            )
            .await
            .expect("version 2");
        [first.handle, second.handle]
    }

    async fn rows(&self) -> i64 {
        sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM proxiima_core.memory)
                  + (SELECT count(*) FROM proxiima_core.ingest_keys)",
        )
        .fetch_one(&self.admin)
        .await
        .expect("row count")
    }

    async fn head_of(&self, version: &str) -> String {
        sqlx::query_scalar::<_, Uuid>(
            "SELECT h.t FROM proxiima_core.memory_head h
               JOIN proxiima_core.memory m ON m.handle = h.handle WHERE m.t = $1",
        )
        .bind(version.parse::<Uuid>().expect("a version id"))
        .fetch_one(&self.admin)
        .await
        .expect("series head")
        .to_string()
    }

    async fn close(self) {
        self.admin.close().await;
        self.built.shutdown().await;
    }
}

#[derive(Debug)]
struct Written {
    handle: String,
    replayed: bool,
    superseded: Option<String>,
}

impl From<Value> for Written {
    fn from(answer: Value) -> Self {
        Self {
            handle: text(&answer["handle"]),
            replayed: answer["idempotent_replay"] == true,
            superseded: answer["superseded"].as_str().map(str::to_owned),
        }
    }
}

impl Written {
    fn episode(answer: &Value, handle: &Value) -> Self {
        Self {
            handle: text(handle),
            replayed: answer["replayed"][0] == *handle,
            superseded: answer["superseded"][0].as_str().map(str::to_owned),
        }
    }
}

fn text(value: &Value) -> String {
    value.as_str().expect("a string").to_owned()
}

/// Assert `refused` is the typed conflict and names `head`.
fn assert_head_moved(refused: Result<Written, CoreMcpError>, head: &str, case: &str) {
    match refused {
        Err(CoreMcpError::Tool {
            kind: ToolErrorKind::InvalidRequest,
            message,
        }) if message.starts_with("HeadMoved:") && message.contains(&format!("{head} is;")) => {}
        other => panic!("{case}: expected a moved head {head}, got {other:?}"),
    }
}

#[tokio::test]
async fn a_conditional_revision_of_an_older_version_is_refused_and_writes_nothing() {
    let f = Fixture::new("proxiima_if_head_refused").await;
    for surface in SURFACES {
        let [first, second] = f.two_versions(surface).await;
        let rows = f.rows().await;
        let refused = f
            .write(surface, "stale edit", Some((&first, json!(true))))
            .await;
        assert_head_moved(refused, &second, &format!("{surface:?}"));
        assert_eq!(f.head_of(&first).await, second, "{surface:?}: the head");
        assert_eq!(f.rows().await, rows, "{surface:?}: no row is added");
    }
    f.close().await;
}

#[tokio::test]
async fn a_conditional_revision_of_the_head_is_admitted_and_replays_after_the_head_moved() {
    let f = Fixture::new("proxiima_if_head_admitted").await;
    for surface in SURFACES {
        let [_, second] = f.two_versions(surface).await;
        let body = format!("{surface:?} v3");
        let revise = || f.write(surface, &body, Some((&second, json!(true))));
        let third = revise().await.expect("the head is named");
        assert!(!third.replayed, "{surface:?}: {third:?}");
        assert_eq!(third.superseded.as_deref(), Some(second.as_str()));

        let fourth = f
            .write(
                surface,
                &format!("{surface:?} v4"),
                Some((&third.handle, Value::Null)),
            )
            .await
            .expect("version 4 moves the head on");
        let repeated = revise().await;
        if surface == Surface::Interpret {
            // It takes no request key, so its repeat is a new revision.
            assert_head_moved(repeated, &fourth.handle, "Interpret repeat");
            continue;
        }
        let repeated = repeated.expect("a committed key answers");
        assert!(repeated.replayed, "{surface:?}: {repeated:?}");
        assert_eq!(repeated.handle, third.handle, "{surface:?}");
        assert_eq!(f.head_of(&second).await, fourth.handle, "{surface:?}");
    }
    f.close().await;
}

/// The flag left out and `false` are one request: the older version is
/// admitted, and a key written one way replays the other. With the flag it is
/// another request.
#[tokio::test]
async fn a_revision_without_the_flag_is_admitted_on_an_older_live_version() {
    let f = Fixture::new("proxiima_if_head_absent").await;
    for surface in SURFACES {
        let [first, second] = f.two_versions(surface).await;
        let body = format!("{surface:?} v3");
        let third = f
            .write(surface, &body, Some((&first, Value::Null)))
            .await
            .expect("an older live version is admitted");
        assert_eq!(third.superseded.as_deref(), Some(second.as_str()));
        assert_eq!(f.head_of(&first).await, third.handle, "{surface:?}");
        if surface == Surface::Interpret {
            continue;
        }

        let replay = f
            .write(surface, &body, Some((&first, json!(false))))
            .await
            .expect("`if_head: false` is the request without it");
        assert!(replay.replayed, "{surface:?}: {replay:?}");
        assert_eq!(replay.handle, third.handle, "{surface:?}");
        let other = f
            .write(surface, &body, Some((&first, json!(true))))
            .await
            .expect_err("the flag makes it another request")
            .to_string();
        assert!(
            other.contains("IdempotencyConflict") && other.contains(&third.handle),
            "{surface:?}: {other}"
        );
    }
    f.close().await;
}

#[tokio::test]
async fn if_head_without_supersedes_is_invalid_input() {
    let f = Fixture::new("proxiima_if_head_alone").await;
    let rows = f.rows().await;
    let note = json!({"title": "t", "body": "b", "idempotency_key": "k", "if_head": true});
    let mut derivation = note.clone();
    derivation["source_handles"] = json!([f.source]);
    let mut derive = derivation.clone();
    derive["kind"] = json!("Abstraction");
    for (tool, args) in [
        ("core_remember", note.clone()),
        ("core_derive", derive),
        (
            "core_interpret",
            json!({"claim": "c", "subjects": [f.source], "if_head": true}),
        ),
        ("core_episode_commit", json!({"remember": [note]})),
        ("core_episode_commit", json!({"derive": derivation})),
    ] {
        match f.call(tool, args).await {
            Err(CoreMcpError::Tool {
                kind: ToolErrorKind::InvalidInput,
                message,
            }) if message.contains("if_head requires supersedes") => {}
            other => panic!("{tool}: {other:?}"),
        }
    }
    assert_eq!(f.rows().await, rows, "nothing is written");
    f.close().await;
}

/// `Proxiima.ForgetRestore.repairHead`: a forgotten head leaves the newest
/// live version as the head, so a conditional revision may name it.
#[tokio::test]
async fn after_the_head_is_forgotten_the_newest_live_version_is_the_head() {
    let f = Fixture::new("proxiima_if_head_forget").await;
    for surface in [Surface::Remember, Surface::Derive, Surface::Interpret] {
        let [first, second] = f.two_versions(surface).await;
        f.admit("core_forget", json!({"memory": second})).await;
        let third = f
            .write(
                surface,
                &format!("{surface:?} v3"),
                Some((&first, json!(true))),
            )
            .await
            .expect("version 1 is the head again");
        assert_eq!(third.superseded.as_deref(), Some(first.as_str()));
    }
    f.close().await;
}

/// The head an earlier item of the call wrote rolls back with the call, so
/// the refusal names the two items and not that version.
#[tokio::test]
async fn a_conditional_item_on_a_series_revised_earlier_in_the_call_is_refused() {
    let f = Fixture::new("proxiima_if_head_episode").await;
    let [first, second] = f.two_versions(Surface::Remember).await;
    let rows = f.rows().await;
    let item = |key: &str, prior: &str, if_head: bool| {
        json!({
            "title": key, "body": key, "idempotency_key": key,
            "supersedes": prior, "if_head": if_head,
        })
    };
    for earlier_requires_head in [false, true] {
        let refused = f
            .call(
                "core_episode_commit",
                json!({"remember": [
                    item("earlier", &second, earlier_requires_head),
                    item("later", &second, true),
                ]}),
            )
            .await;
        match refused {
            Err(CoreMcpError::Tool {
                kind: ToolErrorKind::InvalidInput,
                message,
            }) if message.contains("remember:1") && message.contains("remember:0") => {}
            other => panic!("{other:?}"),
        }
        assert_eq!(f.rows().await, rows, "the whole call rolls back");
    }

    // An unconditional later item lands on top of a conditional earlier one.
    let both = f
        .admit(
            "core_episode_commit",
            json!({"remember": [item("one", &second, true), item("two", &second, false)]}),
        )
        .await;
    let one = text(&both["remembered"][0]);
    assert_eq!(both["superseded"], json!([second, one]), "{both}");
    let head = text(&both["remembered"][1]);

    // An earlier item that only replays revised nothing: the head it meets
    // was committed before the call and is named.
    let refused = f
        .call(
            "core_episode_commit",
            json!({"remember": [item("two", &second, false), item("later", &first, true)]}),
        )
        .await
        .map(|answer| Written::episode(&answer, &answer["remembered"][1]));
    assert_head_moved(refused, &head, "behind a replayed item");
    f.close().await;
}

/// A note replaces a note and a decision a decision. Whoever mixes them up is
/// told what the named memory is and how to replace it, and each way told works.
#[tokio::test]
async fn an_entry_of_another_kind_is_refused_with_the_way_to_replace_it() {
    let fixture = Fixture::new("proxiima_replace_another_kind").await;
    let handle = async |tool: &str, args: Value| text(&fixture.admit(tool, args).await["handle"]);
    let note = |body: &str, key: &str, more: Value| {
        let mut args = json!({"title": "Shop hours", "body": body, "idempotency_key": key});
        args.as_object_mut()
            .expect("object")
            .extend(more.as_object().expect("object").clone());
        args
    };
    let closes = |day: &str, supersedes: Option<&str>| {
        json!({"statement": format!("The shop closes on {day}."), "supersedes": supersedes,
               "rests_on": [{"said": format!("We close on {day}."), "speaker": "person"}]})
    };
    let noted = handle(
        "core_remember",
        note("The shop closes on Mondays.", "noted", json!({})),
    )
    .await;
    let decided = handle("core_decide", closes("Tuesdays", None)).await;
    let turn = handle(
        "core_record_utterance",
        json!({"conversation_id": "codex/shop", "speaker": "user", "text": "We close on Fridays."}),
    )
    .await;

    let replaces = |named: &str| note("It closes on Fridays.", "new", json!({"supersedes": named}));
    let rows = fixture.rows().await;
    for (tool, args, instead) in [
        (
            "core_decide",
            closes("Fridays", Some(&noted)),
            "a note: save this without `supersedes` and what goes with it, then replace the note \
             with core_remember",
        ),
        (
            "core_decide",
            closes("Fridays", Some(&turn)),
            "leave out `supersedes`",
        ),
        (
            "core_remember",
            replaces(&decided),
            "a decision: correct it with core_decide, its newest version",
        ),
        (
            "core_episode_commit",
            json!({"remember": [note("The shop is on Elm Street.", "street", json!({})),
                                replaces(&decided)]}),
            "a decision: correct it with core_decide, its newest version",
        ),
        ("core_remember", replaces(&turn), "leave out `supersedes`"),
    ] {
        match fixture.call(tool, args.clone()).await {
            Err(CoreMcpError::Tool {
                kind: ToolErrorKind::InvalidInput,
                message,
            }) if message.contains(instead) => {}
            other => panic!("{tool} {args}: {other:?}"),
        }
        assert_eq!(fixture.rows().await, rows, "{tool} {args}");
    }

    // What the refusals say goes through.
    let new = fixture.admit("core_decide", closes("Fridays", None)).await;
    assert!(new["handle"].is_string(), "{new}");
    assert_eq!(new["idempotent_replay"], false, "{new}");
    assert!(new.get("superseded").is_none(), "{new}");
    let again = fixture.admit("core_remember", replaces(&noted)).await;
    assert_eq!(again["superseded"], noted.as_str(), "{again}");
    let again = fixture
        .admit("core_decide", closes("Fridays", Some(&decided)))
        .await;
    assert_eq!(again["superseded"], decided.as_str(), "{again}");
    fixture.close().await;
}
