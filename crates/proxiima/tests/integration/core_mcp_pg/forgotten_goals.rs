//! A closed Goal is forgotten and restored by the tools that forget and
//! restore a memory (`Proxiima.ForgetRestore.goalForgetAdmission`).

use std::collections::BTreeMap;

use proxiima_core::verbs::goal_write::{
    GoalAuthorship, GoalCreateRequest, GoalDependencyRef, GoalTopologyWrite, IdempotencyKey,
};
use proxiima_core::{GoalId, GroupId, OwnerId, Relation, Role, SimpleTextGoalV1, UserId};
use serde_json::{Value, json};
use uuid::Uuid;

use super::goal_evidence_kinds::{Env, handle_of};
use super::read_everything::{Cue, read_everything};
use super::{ResolvedAuthz, space_authz, test_embedding};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// The word every text of the forgotten Goal holds, and no other text.
const WORD: &str = "goalneedle";
/// The word of the memory the Goal publishes to its guests.
const PUBLISHED: &str = "leafneedle";

/// The version a Goal write answers, and its series.
fn ids_of(written: &Value) -> TestResult<(String, String)> {
    let series = written["goal_handle"].as_str().ok_or("goal handle")?;
    Ok((handle_of(written)?, series.to_owned()))
}

fn user() -> OwnerId {
    OwnerId::from(UserId::new(Uuid::now_v7()))
}

/// A Group with an administrator, a member who reads and a guest one Goal
/// invites.
struct Home {
    env: Env,
    admin: OwnerId,
    member: (OwnerId, ResolvedAuthz),
    guest: (OwnerId, ResolvedAuthz),
    fact: String,
    target: String,
}

impl Home {
    async fn new(prefix: &str) -> TestResult<Self> {
        let (group, admin) = (OwnerId::from(GroupId::new(Uuid::now_v7())), user());
        let env = Env::telling(prefix, group, admin, test_embedding()).await?;
        let (member, guest) = (user(), user());
        let reads = env.stored_in(member, group, Role::viewer()).await?;
        env.store_relation(member, group, Relation::Viewer).await?;
        let fact = env.remember("seed").await?;
        let target = env.interpret("why", &fact).await?;
        Ok(Self {
            admin,
            member: (member, reads),
            guest: (guest, space_authz(guest, vec![guest], Role::viewer())),
            fact,
            target,
            env,
        })
    }

    async fn goal(&self, args: Value) -> TestResult<Value> {
        let answer = self.env.call("core_goal", args.clone()).await;
        answer.map_err(|refused| format!("{args}: {refused}").into())
    }

    /// Set a Goal called `title` and answer its first version, which an edit
    /// names, and its series.
    async fn set(&self, title: &str, more: Value) -> TestResult<(String, String)> {
        let mut args = json!({
            "action": "set", "schema_id": "core/simple-text-v1", "title": title, "text": title,
            "body": {}, "evidence": [self.fact], "motivated_by": [self.target],
            "idempotency_key": title,
        });
        let more = more.as_object().ok_or("more arguments")?.clone();
        args.as_object_mut().ok_or("arguments")?.extend(more);
        ids_of(&self.goal(args).await?)
    }

    /// One edit of the version `goal`, and the version it wrote.
    async fn edit(&self, action: &str, goal: &str, more: Value) -> TestResult<String> {
        let mut args = json!({"action": action, "goal": goal});
        let more = more.as_object().ok_or("more arguments")?.clone();
        args.as_object_mut().ok_or("arguments")?.extend(more);
        handle_of(&self.goal(args).await?)
    }

    /// The one child `title` of the version `parent`: its version and series.
    async fn child(&self, parent: &str, title: &str) -> TestResult<(String, String)> {
        let args = json!({
            "action": "decompose", "goal": parent, "motivated_by": [self.target],
            "idempotency_key": title, "children": [{
                "schema_id": "core/simple-text-v1", "title": title, "text": title,
                "body": {}, "evidence": [self.fact]}]});
        ids_of(&self.goal(args).await?["children"][0])
    }

    async fn forget(&self, goal: &str) -> Result<Value, proxiima::CoreMcpError> {
        self.env.call("core_forget", json!({"memory": goal})).await
    }

    async fn restore(&self, goal: &str) -> Result<Value, proxiima::CoreMcpError> {
        self.env.call("core_restore", json!({"memory": goal})).await
    }

    /// What each reader reads, once every vector is there.
    async fn everything(&self, cue: &Cue) -> TestResult<BTreeMap<&str, BTreeMap<String, String>>> {
        self.env.embed_queued().await?;
        let (member, guest) = (&self.member, &self.guest);
        Ok(BTreeMap::from([
            (
                "admin",
                read_everything(&self.env, self.admin, self.env.authz(), cue).await,
            ),
            (
                "member",
                read_everything(&self.env, member.0, &member.1, cue).await,
            ),
            (
                "guest",
                read_everything(&self.env, guest.0, &guest.1, cue).await,
            ),
        ]))
    }
}

/// The requests whose answer holds `word`.
fn holding<'a>(answers: &'a BTreeMap<String, String>, word: &str) -> Vec<&'a str> {
    answers
        .iter()
        .filter(|(_, answer)| answer.contains(word))
        .map(|(request, _)| request.as_str())
        .collect()
}

/// A Goal with a parent, a child, a follow-up, a guest, a published memory, a
/// Perspective written while working on it, an earlier wording, a pause reason and a closing note.
struct Kin {
    goal: String,
    first: String,
    parent: String,
    child: String,
    follow_up: String,
    cue: Cue,
}

impl Home {
    async fn kin(&self) -> TestResult<Kin> {
        let (umbrella, parent) = self.set("umbrella", json!({})).await?;
        let (first, goal) = self.child(&umbrella, &format!("{WORD} first")).await?;
        let (splinter, child) = self.child(&first, "splinter").await?;
        self.goal(json!({
            "action": "grant_access", "goal": goal, "subject": self.guest.0.into_inner(),
            "read_ceiling": "Perspective", "write_ceiling": "None", "manage": false}))
            .await?;
        let published = self.env.remember(PUBLISHED).await?;
        self.goal(json!({
            "action": "publish", "goal": goal, "memory": published, "permitted_use": "Read"}))
            .await?;
        let thought = json!({
            "claim": "the old wall holds", "confidence": 80, "subjects": [self.fact],
            "working_goal": goal});
        let thought = handle_of(&self.env.call("core_interpret", thought).await?)?;
        let words = json!({"title": format!("{WORD} second"), "text": format!("{WORD} again")});
        let second = self.edit("modify", &first, words).await?;
        let why = json!({"pending": "keep", "reason": format!("{WORD} waits for parts")});
        let paused = self.edit("pause", &second, why).await?;
        self.edit("abandon", &splinter, json!({"reason": "no use"}))
            .await?;
        let resumed = self.edit("resume", &paused, json!({})).await?;
        let why = json!({"reason": format!("{WORD} is done"), "evidence": [self.fact]});
        let last = self.edit("mark_achieved", &resumed, why).await?;
        let (_, follow_up) = self.set("sequel", json!({"follows": goal})).await?;
        let admin = self.env.admin().await?;
        let told: Vec<Uuid> = sqlx::query_scalar(
            "SELECT t FROM proxiima_core.goal_change_v1 WHERE series = $1
              UNION SELECT close_fact_t FROM proxiima_core.goal
                     WHERE handle = $1 AND close_fact_t IS NOT NULL",
        )
        .bind(Uuid::parse_str(&goal)?)
        .fetch_all(&admin)
        .await?;
        assert_eq!(told.len(), 6, "five changes and the close");
        let cue = Cue {
            words: WORD,
            space: self.env.owner,
            ids: [
                &goal, &first, &last, &parent, &child, &follow_up, &published, &thought,
            ]
            .into_iter()
            .cloned()
            .chain(told.iter().map(Uuid::to_string))
            .collect(),
        };
        Ok(Kin {
            goal,
            first,
            parent,
            child,
            follow_up,
            cue,
        })
    }
}

/// No read the catalog lists shows a word of a forgotten Goal, but the list of
/// what was forgotten, and a restore brings back each answer as it was, a search
/// by word and by vector included.
#[tokio::test]
async fn a_forgotten_goal_is_in_no_read_and_comes_back_whole() -> TestResult {
    let home = Home::new("proxiima_forgotten_goal_reads").await?;
    let kin = home.kin().await?;
    let before = home.everything(&kin.cue).await?;
    for reader in ["admin", "member"] {
        let shown = holding(&before[reader], WORD);
        for read in [
            "core_recall",
            "proxiima://goals",
            "proxiima://goal/",
            "proxiima://memory/",
        ] {
            assert!(
                shown.iter().any(|request| request.starts_with(read)),
                "{reader} {read}"
            );
        }
        let by_vector = |request: &&str| {
            request.starts_with("core_recall")
                && request.contains("nothing it says")
                && !request.contains("subjects")
        };
        assert!(shown.iter().any(by_vector), "{reader}: {shown:?}");
    }
    assert!(!holding(&before["guest"], WORD).is_empty());
    assert!(!holding(&before["guest"], PUBLISHED).is_empty());

    home.forget(&kin.first).await?;
    let forgotten = home.everything(&kin.cue).await?;
    // Who may bring it back is told its title in the one list made for that.
    for (reader, shown) in [
        ("admin", vec!["proxiima://memories/forgotten"]),
        ("member", vec![]),
        ("guest", vec![]),
    ] {
        assert_eq!(holding(&forgotten[reader], WORD), shown, "{reader}");
    }
    assert_eq!(holding(&forgotten["guest"], PUBLISHED), Vec::<&str>::new());
    assert!(!holding(&forgotten["member"], PUBLISHED).is_empty());

    // Its parent, child and follow-up stay, and show it as a Goal the reader
    // cannot read: a child still names the series of its parent.
    let read = async |goal: &str| home.env.read(&format!("proxiima://goal/{goal}")).await;
    assert_eq!(read(&kin.parent).await?["children"], json!([]));
    assert_eq!(read(&kin.follow_up).await?["follows"], Value::Null);
    assert_eq!(read(&kin.child).await?["parent_handle"], kin.goal.as_str());
    let absent = read(&kin.goal).await.expect_err("forgotten");
    assert_eq!(
        absent.kind(),
        proxiima::CoreMcpErrorKind::NotFound,
        "{absent:?}"
    );
    let listed = |state: &'static str| {
        let uri = format!("proxiima://goals?state={state}");
        async { Ok::<_, proxiima::CoreMcpError>(home.env.read(&{ uri }).await?.to_string()) }
    };
    assert!(listed("Abandoned").await?.contains(&kin.child));
    assert!(!listed("Achieved").await?.contains(&kin.goal));

    let restored = home.restore(&kin.goal).await?;
    assert_eq!(restored["restored"].as_array().map(Vec::len), Some(1));
    let after = home.everything(&kin.cue).await?;
    for (reader, answers) in &before {
        for (request, answer) in answers {
            assert_eq!(&after[reader][request], answer, "{reader} {request}");
        }
    }
    home.env.shutdown().await;
    Ok(())
}

/// Only a closed Goal is forgotten, and none that an open Goal waits on. Each
/// refusal names the next step, and the step lets the forget through.
#[tokio::test]
async fn an_open_goal_and_an_awaited_one_stay() -> TestResult {
    let home = Home::new("proxiima_forgotten_goal_refusals").await?;
    let (version, goal) = home.set("orchard", json!({})).await?;
    let (waiting, _) = home.set("cider", json!({"prerequisites": [goal]})).await?;

    let open = home.forget(&goal).await.expect_err("open").to_string();
    assert!(open.contains("InvalidInput"), "{open}");
    assert!(open.contains("abandon it or mark it achieved"), "{open}");

    home.edit("mark_achieved", &version, json!({"evidence": [home.fact]}))
        .await?;
    let awaited = home.forget(&goal).await.expect_err("awaited").to_string();
    assert!(awaited.contains("InvalidInput"), "{awaited}");
    assert!(awaited.contains("modify what they wait on"), "{awaited}");
    assert!(awaited.contains(&waiting), "{awaited} names {waiting}");

    home.edit("modify", &waiting, json!({"prerequisites": []}))
        .await?;
    home.forget(&goal).await?;

    // Nothing starts to wait on it while it is forgotten.
    let late = home.set("perry", json!({"prerequisites": [goal]})).await;
    assert!(late.is_err(), "{late:?}");
    let follows = home.set("jam", json!({"follows": goal})).await;
    assert!(follows.is_err(), "{follows:?}");
    home.env.shutdown().await;
    Ok(())
}

/// A new Goal takes no dependency on a forgotten Goal, and is told what it is
/// told of an id nobody used. One that had it keeps it through an edit.
#[tokio::test]
async fn a_forgotten_goal_is_no_new_dependency() -> TestResult {
    let home = Home::new("proxiima_forgotten_goal_dependency").await?;
    let (version, goal) = home.set("orchard", json!({})).await?;
    let on = |version: Uuid, key: &'static str| {
        let request = GoalCreateRequest {
            owner: home.env.owner,
            topology: GoalTopologyWrite::new(
                Vec::new(),
                vec![GoalDependencyRef::new(GoalId::new(version))],
                Vec::new(),
            )
            .expect("one dependency"),
            title: key.into(),
            text: key.into(),
            payload: SimpleTextGoalV1 {},
            request_id: IdempotencyKey::new(key).expect("key"),
            authorship: GoalAuthorship::User,
            author_self_perspective_id: None,
        };
        home.env.engine().create_goal(home.env.authz(), request)
    };
    let closed = home
        .edit("mark_achieved", &version, json!({"evidence": [home.fact]}))
        .await?;
    let closed = Uuid::parse_str(&closed)?;
    let held = on(closed, "cider").await?;
    home.forget(&goal).await?;

    let hidden = on(closed, "perry").await.expect_err("forgotten");
    let absent = on(Uuid::now_v7(), "jam").await.expect_err("absent");
    assert_eq!(hidden.to_string(), absent.to_string());
    home.edit(
        "modify",
        &held.goal_id.into_inner().to_string(),
        json!({"text": "dry cider"}),
    )
    .await?;
    home.env.shutdown().await;
    Ok(())
}

/// Whoever works the Goals of its space and writes there forgets and restores a
/// Goal. Everybody else, a viewer of the space and a guest who works and manages
/// this Goal included, gets the answer an absent id gets.
#[tokio::test]
async fn only_who_writes_in_its_space_forgets_a_goal() -> TestResult {
    let home = Home::new("proxiima_forgotten_goal_rights").await?;
    let group = home.env.owner;
    let (version, goal) = home.set("orchard", json!({})).await?;
    home.goal(json!({
        "action": "grant_access", "goal": goal, "subject": home.guest.0.into_inner(),
        "read_ceiling": "Perspective", "write_ceiling": "Perspective",
        "works_goals": true, "manage": true}))
        .await?;
    home.edit("abandon", &version, json!({})).await?;

    let mut refused = vec![home.guest.clone(), {
        let stranger = user();
        (
            stranger,
            space_authz(stranger, vec![stranger], Role::admin()),
        )
    }];
    let mut writers = Vec::new();
    for relation in Relation::ALL {
        let person = user();
        let authz = home.env.stored_in(person, group, relation.role()).await?;
        home.env.store_relation(person, group, relation).await?;
        match relation {
            Relation::Admin | Relation::Editor => writers.push((person, authz)),
            Relation::Viewer | Relation::Ingest => refused.push((person, authz)),
        }
    }

    let absent = Uuid::now_v7().to_string();
    let ask = |(person, authz): (OwnerId, ResolvedAuthz), tool: &'static str, args: Value| {
        let env = &home.env;
        async move { env.call_as_member(person, &authz, tool, args).await }
    };
    for (writer, forgotten) in writers
        .iter()
        .flat_map(|writer| [(writer, false), (writer, true)])
    {
        // Signed in as an admin or an editor, a viewer by now.
        let mut refused = refused.clone();
        for sealed in [Role::admin(), Role::editor()] {
            let demoted = user();
            let authz = home.env.stored_in(demoted, group, sealed).await?;
            home.env
                .store_relation(demoted, group, Relation::Viewer)
                .await?;
            refused.push((demoted, authz));
        }
        for other in &refused {
            for (tool, space) in [
                ("core_forget", json!({})),
                ("core_restore", json!({})),
                ("core_forget", json!({"space": group})),
                ("core_restore", json!({"space": group})),
            ] {
                let named = |id: &str| {
                    let mut args = space.clone();
                    args["memory"] = id.into();
                    ask(other.clone(), tool, args)
                };
                let (answer, missing) = (named(&goal).await, named(&absent).await);
                assert_eq!(
                    format!("{answer:?}").replace(&goal, "<id>"),
                    format!("{missing:?}").replace(&absent, "<id>"),
                    "{tool} {space}, forgotten: {forgotten}"
                );
                assert!(answer.is_err(), "{answer:?}");
            }
        }
        let tool = if forgotten {
            "core_restore"
        } else {
            "core_forget"
        };
        let elsewhere = json!({"memory": goal, "space": writer.0.to_string()});
        let elsewhere = home
            .env
            .call_as_member(writer.0, &writer.1, tool, elsewhere);
        assert!(elsewhere.await.is_err(), "it is in the group's space");
        ask(writer.clone(), tool, json!({"memory": goal})).await?;
    }
    home.env.shutdown().await;
    Ok(())
}

/// A repeated forget, restore and `core_goal` call answer as they do for a
/// memory: a forget finds nothing, a restore changes nothing, and an
/// idempotency key keeps its request.
#[tokio::test]
async fn repeats_answer_as_for_a_forgotten_memory() -> TestResult {
    let home = Home::new("proxiima_forgotten_goal_repeats").await?;
    let env = &home.env;
    let remember = |body: &'static str| {
        let args = json!({"title": "orchard", "body": body, "tags": [], "idempotency_key": "one"});
        env.call("core_remember", args)
    };
    let set = |text: &'static str| {
        let args = json!({
            "action": "set", "schema_id": "core/simple-text-v1", "title": "orchard",
            "text": text, "body": {}, "evidence": [home.fact], "motivated_by": [home.target],
            "idempotency_key": "one"});
        env.call("core_goal", args)
    };
    let memory = handle_of(&remember("trees").await?)?;
    let made = set("trees").await?;
    let version = handle_of(&made)?;
    let close = json!({"action": "abandon", "goal": version, "idempotency_key": "two"});
    let closed = env.call("core_goal", close.clone()).await?;

    for id in [&memory, &version] {
        home.forget(id).await?;
        let again = home.forget(id).await.expect_err("forgotten already");
        assert_eq!(
            again.kind(),
            proxiima::CoreMcpErrorKind::NotFound,
            "{again:?}"
        );
    }
    let (told, replayed) = (remember("trees").await?, set("trees").await?);
    assert_eq!(told["handle"], memory.as_str(), "{told}");
    assert_eq!(told["forgotten"], true, "{told}");
    assert_eq!(replayed["handle"], version.as_str(), "{replayed}");
    assert_eq!(replayed["forgotten"], true, "{replayed}");
    let replayed = env.call("core_goal", close).await?;
    assert_eq!(replayed["handle"], closed["handle"], "{replayed}");
    assert_eq!(replayed["forgotten"], true, "{replayed}");
    for (id, changed) in [
        (&memory, remember("bushes").await),
        (&version, set("bushes").await),
    ] {
        let text = changed.expect_err("another request").to_string();
        assert!(text.contains("IdempotencyConflict"), "{text}");
        assert!(text.contains(id.as_str()), "{text}");
    }
    // A new request finds no Goal.
    for action in ["modify", "resume", "abandon"] {
        let mut args = json!({
            "action": action, "goal": closed["handle"], "idempotency_key": action});
        if action == "modify" {
            args["text"] = "roots".into();
        }
        let refused = env.call("core_goal", args).await.expect_err("forgotten");
        assert_eq!(
            refused.kind(),
            proxiima::CoreMcpErrorKind::NotFound,
            "{refused:?}"
        );
    }

    for id in [&memory, &version] {
        assert_eq!(home.restore(id).await?, json!({"restored": [id]}));
        let live = home.restore(id).await?;
        assert_eq!(live, json!({"restored": [], "already_live": [id]}));
    }
    assert!(set("trees").await?["forgotten"].is_null());
    home.env.shutdown().await;
    Ok(())
}

/// A viewer, who works the Goal and may not forget it, repeats a request about it
/// after somebody else forgot it.
#[tokio::test]
async fn a_viewer_repeats_a_request_about_a_forgotten_goal() -> TestResult {
    let home = Home::new("proxiima_forgotten_goal_viewer_repeats").await?;
    let (version, goal) = home.set("orchard", json!({})).await?;
    let close = || {
        let args = json!({"action": "abandon", "goal": version, "space": home.env.owner,
            "idempotency_key": "close"});
        home.env
            .call_as_member(home.member.0, &home.member.1, "core_goal", args)
    };
    let closed = close().await?;
    home.forget(&goal).await?;
    let repeated = close().await?;
    assert_eq!(repeated["handle"], closed["handle"], "{repeated}");
    assert_eq!(repeated["forgotten"], true, "{repeated}");
    home.env.shutdown().await;
    Ok(())
}

/// The Fact that tells of a pause holds its reason, so it does not come back
/// before its Goal; one forgotten before the Goal stays forgotten after it.
#[tokio::test]
async fn a_change_fact_comes_back_with_its_goal() -> TestResult {
    let home = Home::new("proxiima_forgotten_goal_changes").await?;
    let kin = home.kin().await?;
    let admin = home.env.admin().await?;
    let of_kind = |kind: &'static str| {
        sqlx::query_scalar::<_, Uuid>(
            "SELECT t FROM proxiima_core.goal_change_v1
              WHERE series = $1::uuid AND change_kind::text = $2",
        )
        .bind(Uuid::parse_str(&kin.goal).expect("a goal handle"))
        .bind(kind)
        .fetch_one(&admin)
    };
    let (pause, modify) = (of_kind("pause").await?, of_kind("modify").await?);
    home.forget(&modify.to_string()).await?;
    home.forget(&kin.goal).await?;
    let alone = home.restore(&pause.to_string()).await.expect_err("alone");
    assert!(alone.to_string().contains("restore the Goal"), "{alone}");
    home.restore(&kin.goal).await?;
    assert!(
        home.env
            .read(&format!("proxiima://memory/{pause}"))
            .await
            .is_ok()
    );
    assert!(
        home.env
            .read(&format!("proxiima://memory/{modify}"))
            .await
            .is_err()
    );
    home.restore(&modify.to_string()).await?;
    admin.close().await;
    home.env.shutdown().await;
    Ok(())
}

/// A write that starts to wait on a Goal and a forget of it never both
/// succeed, whichever is first.
#[tokio::test]
async fn a_forget_and_a_new_wait_exclude_each_other() -> TestResult {
    let home = Home::new("proxiima_forgotten_goal_race").await?;
    let (mut waiting, _) = home.set("cider", json!({})).await?;
    let (mut forgotten, mut waits) = (0, 0);
    for round in 0..24 {
        let (version, goal) = home.set(&format!("orchard {round}"), json!({})).await?;
        home.edit("mark_achieved", &version, json!({"evidence": [home.fact]}))
            .await?;
        let wait = home.env.call(
            "core_goal",
            json!({
                "action": "modify", "goal": waiting, "text": format!("cider {round}"),
                "prerequisites": [goal]}),
        );
        let (forget, wait) = tokio::join!(home.forget(&goal), wait);
        assert_ne!(forget.is_ok(), wait.is_ok(), "{forget:?} {wait:?}");
        if let Err(refused) = &forget {
            assert_eq!(
                refused.kind(),
                proxiima::CoreMcpErrorKind::InvalidInput,
                "{refused:?}"
            );
        }
        forgotten += usize::from(forget.is_ok());
        waits += usize::from(wait.is_ok());
        if let Ok(waits) = &wait {
            waiting = handle_of(waits)?;
        }
    }
    assert_eq!(forgotten + waits, 24);
    home.env.shutdown().await;
    Ok(())
}

/// A forgotten Goal keeps its rows until its space is erased, and then no table
/// holds a word of it.
#[tokio::test]
async fn an_erased_space_keeps_no_word_of_a_forgotten_goal() -> TestResult {
    let home = Home::new("proxiima_forgotten_goal_erase").await?;
    let kin = home.kin().await?;
    home.env.embed_queued().await?;
    let admin = home.env.admin().await?;
    let holding = || {
        sqlx::query_scalar::<_, String>(
            "SELECT table_name::text FROM information_schema.tables
              WHERE table_schema = 'proxiima_core' AND table_type = 'BASE TABLE'
                AND query_to_xml(format('SELECT * FROM proxiima_core.%I', table_name),
                                 false, false, '')::text LIKE '%' || $1 || '%'
              ORDER BY 1",
        )
        .bind(WORD)
        .fetch_all(&admin)
    };
    let undelivered = || {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM proxiima_core.publication_outbox
              WHERE position(convert_to($1, 'UTF8') IN envelope) > 0",
        )
        .bind(WORD)
        .fetch_one(&admin)
    };
    assert_eq!(undelivered().await?, 1, "the pause and its reason");
    home.forget(&kin.goal).await?;
    assert_eq!(undelivered().await?, 0);
    assert_eq!(
        holding().await?,
        ["goal", "goal_change_v1", "goal_replay_declaration"]
    );
    // A host erases a Group its members have left.
    home.env.revoke(home.env.authz()).await?;
    home.env.revoke(&home.member.1).await?;
    let erased = home
        .env
        .engine()
        .erase_group_owner(&home.env.system(), home.env.owner.as_group())
        .await?;
    assert!(
        matches!(erased, proxiima_core::OwnerEraseOutcome::Completed { .. }),
        "{erased:?}"
    );
    assert_eq!(holding().await?, Vec::<String>::new());
    admin.close().await;
    home.env.shutdown().await;
    Ok(())
}
