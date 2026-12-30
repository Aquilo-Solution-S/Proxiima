//! What was forgotten is listed for whoever may bring it back
//! (`Proxiima.ForgetRestore.namedAfterForget`).

use std::sync::{Arc, Mutex};

use proxiima::spiice::{
    AuthorizationHook, AuthzInput, AuthzOperation, AuthzOutcome, AuthzVeto, Next, RequestBehavior,
    ToolCall, ToolDescriptorView, ToolReply,
};
use proxiima::{AppInfo, InvokingTool, NamedMigrator, SpiiceApp, SpiiceBundle};
use proxiima_core::catalog::core_tools::RestoreTool;
use proxiima_core::{
    AuthPath, AuthzContext, GroupId, OwnerId, Relation, Role, SpiiceRegistry, SpiiceRegistryError,
    Tool, ToolCtx, ToolError, UserId,
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::goal_evidence_kinds::{Env, handle_of};
use super::{palette_of, test_embedding, verified};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const LIST: &str = "proxiima://memories/forgotten";

fn user() -> OwnerId {
    OwnerId::from(UserId::new(Uuid::now_v7()))
}

/// The ids an answer lists, in its order.
fn ids(answer: &Value) -> Vec<&str> {
    let listed = answer["forgotten"].as_array().into_iter().flatten();
    listed
        .filter_map(|entry| entry["memory"].as_str())
        .collect()
}

/// The titles an answer lists, in its order.
fn titles(answer: &Value) -> Vec<&str> {
    let listed = answer["forgotten"].as_array().into_iter().flatten();
    listed.filter_map(|entry| entry["title"].as_str()).collect()
}

impl Env {
    async fn forget(&self, id: &str) -> TestResult {
        self.call("core_forget", json!({"memory": id})).await?;
        Ok(())
    }

    /// A finished Goal: its first version and its series.
    async fn finished_goal(&self, title: &str) -> TestResult<(String, String)> {
        self.finished_goal_in("current", title).await
    }

    async fn finished_goal_in(&self, space: &str, title: &str) -> TestResult<(String, String)> {
        let set = json!({"action": "set", "schema_id": "core/simple-text-v1", "title": title,
            "text": title, "space": space});
        let set = self.call("core_goal", set).await?;
        let version = handle_of(&set)?;
        let pause = json!({"action": "pause", "goal": version, "pending": "keep",
            "reason": format!("{title} has to wait")});
        let paused = handle_of(&self.call("core_goal", pause).await?)?;
        self.call("core_goal", json!({"action": "abandon", "goal": paused}))
            .await?;
        let series = set["goal_handle"].as_str().ok_or("goal handle")?;
        Ok((version, series.to_owned()))
    }

    /// Whether `person` brings `id` back. It is forgotten again after that.
    async fn restores(&self, person: OwnerId, authz: &AuthzContext, id: &str) -> TestResult<bool> {
        let ask = json!({"memory": id});
        let answer = self.call_as_member(person, authz, "core_restore", ask);
        let restores = answer.await.is_ok();
        if restores {
            self.forget(id).await?;
        }
        Ok(restores)
    }
}

/// The spaces whose host keeps something from everybody, and those whose host was told
/// of a write. Each test has spaces of its own.
static KEPT: Mutex<Vec<(OwnerId, Kept)>> = Mutex::new(Vec::new());
static TOLD: Mutex<Vec<OwnerId>> = Mutex::new(Vec::new());

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kept {
    MemoryWrites,
    GoalWrites,
    /// Every write `core_restore` asks for.
    WritesOfRestore,
    /// `core_restore` itself.
    RestoreTool,
}

fn keeps(space: OwnerId, what: Kept) -> bool {
    KEPT.lock().expect("what is kept").contains(&(space, what))
}

const RESTORE: InvokingTool = InvokingTool {
    name: RestoreTool::NAME,
    effect: RestoreTool::EFFECT,
};

#[derive(Debug)]
struct KeepingHook;

impl AuthorizationHook for KeepingHook {
    fn veto(&self, input: &AuthzInput<'_>) -> Result<(), AuthzVeto> {
        let write = match input.operation {
            AuthzOperation::Write { .. } => Kept::MemoryWrites,
            AuthzOperation::GoalWork => Kept::GoalWrites,
            _ => return Ok(()),
        };
        let of_restore = input.authz.invoking_tool() == Some(RESTORE);
        if keeps(*input.resolved, write)
            || (of_restore && keeps(*input.resolved, Kept::WritesOfRestore))
        {
            return Err(AuthzVeto("the host keeps this space as it is".into()));
        }
        Ok(())
    }

    fn observe(&self, input: &AuthzInput<'_>, _: AuthzOutcome) {
        if let AuthzOperation::Write { .. } | AuthzOperation::GoalWork = input.operation {
            TOLD.lock().expect("what is told").push(*input.resolved);
        }
    }
}

#[derive(Debug)]
struct KeepingBehavior;

#[async_trait::async_trait]
impl RequestBehavior for KeepingBehavior {
    async fn handle(&self, call: ToolCall, next: Next<'_>) -> Result<ToolReply, ToolError> {
        if call.name == RESTORE.name && keeps(call.ctx.owner(), Kept::RestoreTool) {
            return Err(ToolError::Other("the host restores nothing here".into()));
        }
        next.run(call).await
    }

    fn visible(&self, ctx: &ToolCtx, tool: &ToolDescriptorView<'_>) -> bool {
        tool.name() != RESTORE.name || !keeps(ctx.owner(), Kept::RestoreTool)
    }
}

struct KeepingApp;

impl SpiiceBundle for KeepingApp {
    fn register(registry: &mut SpiiceRegistry) -> Result<(), SpiiceRegistryError> {
        registry.add_authorization_hook(Arc::new(KeepingHook));
        registry.add_request_behavior(KeepingBehavior);
        Ok(())
    }

    fn migrators() -> Vec<NamedMigrator> {
        Vec::new()
    }
}

impl SpiiceApp for KeepingApp {
    fn app_info() -> AppInfo {
        AppInfo {
            id: "forgotten-list-test",
            title: "Forgotten List Test",
            version: "1",
        }
    }
}

/// A later session finds what was forgotten without knowing an id, last forgotten
/// first, and brings it back by what the list says. A Goal stands there once, and
/// not the Facts that tell of its changes.
#[tokio::test]
async fn what_was_forgotten_is_found_again_and_comes_back() -> TestResult {
    let person = user();
    let env = Env::telling("proxiima_forgotten_list", person, person, test_embedding()).await?;
    let walnut = env.remember("walnut order").await?;
    let oak = env.remember("oak order").await?;
    let plan = env.derive("the table is made of walnut", &walnut).await?;
    let (version, stove) = env.finished_goal("repair the stove").await?;
    assert_eq!(titles(&env.read(LIST).await?), Vec::<&str>::new());

    for id in [&walnut, &version, &plan] {
        env.forget(id).await?;
    }
    let list = env.read(LIST).await?;
    let expected = [
        ("the table is made of walnut", "Abstraction", &plan),
        ("repair the stove", "Goal", &stove),
        ("walnut order", "Fact", &walnut),
    ];
    let listed = list["forgotten"].as_array().ok_or("a list")?;
    assert_eq!(listed.len(), expected.len(), "{list}");
    for (entry, (title, kind, id)) in listed.iter().zip(expected) {
        assert_eq!(entry["title"], title, "{list}");
        assert_eq!(entry["kind"], kind, "{list}");
        assert_eq!(entry["memory"], id.as_str(), "{list}");
        assert_eq!(entry["space"], "current", "{list}");
    }
    assert_eq!(list.get("next_cursor"), None);

    for entry in listed {
        let back = json!({"memory": entry["memory"]});
        let restored = env.call("core_restore", back).await?;
        assert_eq!(restored, json!({"restored": [entry["memory"]]}));
    }
    assert_eq!(titles(&env.read(LIST).await?), Vec::<&str>::new());
    for (id, holds) in [(&walnut, "walnut"), (&oak, "oak"), (&plan, "table")] {
        let memory = env.read(&format!("proxiima://memory/{id}")).await?;
        assert!(memory.to_string().contains(holds), "{memory}");
    }
    env.shutdown().await;
    Ok(())
}

/// Entries forgotten at one time stand by their id, whatever they are and wherever:
/// no page skips one or shows it twice.
#[tokio::test]
async fn pages_keep_entries_forgotten_at_one_time_apart() -> TestResult {
    let (group, person) = (OwnerId::from(GroupId::new(Uuid::now_v7())), user());
    let env = Env::telling("proxiima_forgotten_pages", group, person, test_embedding()).await?;
    let mut expected = Vec::new();
    for round in ["first", "second"] {
        for space in ["current", &person.to_string()] {
            let note = json!({"title": round, "body": round, "tags": [], "space": space});
            let note = handle_of(&env.call("core_remember", note).await?)?;
            let claim = json!({"claim": round, "confidence": 80, "subjects": [note],
                "space": space});
            let claim = handle_of(&env.call("core_interpret", claim).await?)?;
            let (version, series) = env.finished_goal_in(space, round).await?;
            for id in [&claim, &note, &version] {
                env.forget(id).await?;
            }
            expected.extend([note, claim, series]);
        }
    }
    expected.sort_unstable_by(|one, other| other.cmp(one));
    let admin = env.admin().await?;
    for at_once in [
        "UPDATE proxiima_core.memory SET forgotten_at = '2026-12-01T00:00:00Z'
          WHERE forgotten_at IS NOT NULL",
        "UPDATE proxiima_core.goal_head SET forgotten_at = '2026-12-01T00:00:00Z'
          WHERE forgotten_at IS NOT NULL",
    ] {
        sqlx::query(at_once).execute(&admin).await?;
    }
    admin.close().await;

    let list = env.read(LIST).await?;
    assert_eq!(ids(&list), expected);
    for entry in list["forgotten"].as_array().ok_or("a list")? {
        assert_eq!(entry["forgotten_at"], "2026-12-01T00:00:00Z", "{entry}");
    }
    for limit in 1..=expected.len() {
        let mut paged = Vec::new();
        let mut page = env.read(&format!("{LIST}?limit={limit}")).await?;
        loop {
            assert!(ids(&page).len() <= limit, "{page}");
            paged.extend(ids(&page).into_iter().map(str::to_owned));
            let Some(next) = page["next_cursor"].as_str() else {
                break;
            };
            let elsewhere = format!("{LIST}?space=current&cursor={next}");
            assert!(env.read(&elsewhere).await.is_err(), "another listing");
            page = env
                .read(&format!("{LIST}?limit={limit}&cursor={next}"))
                .await?;
        }
        assert_eq!(paged, expected, "{limit} a page");
    }
    env.shutdown().await;
    Ok(())
}

/// An entry is called what it was called while it was live, and a memory that had a
/// text and no title has none here.
#[tokio::test]
async fn an_entry_has_the_title_it_had_while_it_was_live() -> TestResult {
    let person = user();
    let env = Env::telling("proxiima_forgotten_title", person, person, test_embedding()).await?;
    let long = "walnut ".repeat(28) + "end.";
    let note = env.remember("oak order").await?;
    let named = json!({"title": long, "body": "the body of the note", "tags": []});
    let named = handle_of(&env.call("core_remember", named).await?)?;
    let said = json!({"speaker": "user", "conversation_id": "table",
        "text": "the first line\nand the second"});
    let said = handle_of(&env.call("core_record_utterance", said).await?)?;
    let plan = env.derive("the table is made of walnut", &note).await?;
    let claim = env.interpret("walnut lasts longer", &note).await?;
    let expected = [
        (&named, Some(long.as_str())),
        (&said, Some("the first line")),
        (&plan, Some("the table is made of walnut")),
        (&claim, None),
    ];
    for (id, title) in expected {
        let live = env.read(&format!("proxiima://memory/{id}")).await?;
        assert_eq!(live["title"].as_str(), title, "{live}");
        env.forget(id).await?;
        let list = env.read(LIST).await?;
        assert_eq!(list["forgotten"][0]["memory"], id.as_str(), "{list}");
        assert_eq!(list["forgotten"][0]["title"].as_str(), title, "{list}");
    }
    env.shutdown().await;
    Ok(())
}

/// A Fact that tells of a change comes back alone when it was forgotten alone, but not
/// while its Goal is forgotten: the list names it exactly then.
#[tokio::test]
async fn a_change_fact_is_listed_while_it_can_come_back_alone() -> TestResult {
    let person = user();
    let env = Env::telling(
        "proxiima_forgotten_change",
        person,
        person,
        test_embedding(),
    )
    .await?;
    let (version, series) = env.finished_goal("repair the stove").await?;
    let admin = env.admin().await?;
    let told = "SELECT t FROM proxiima_core.goal_change_v1 WHERE series = $1 ORDER BY t LIMIT 1";
    let told = sqlx::query_scalar::<_, Uuid>(told).bind(Uuid::parse_str(&series)?);
    let told = told.fetch_one(&admin).await?.to_string();
    admin.close().await;
    env.forget(&told).await?;
    assert_eq!(ids(&env.read(LIST).await?), [&told]);

    env.forget(&version).await?;
    assert_eq!(ids(&env.read(LIST).await?), [&series]);
    let alone = env.call("core_restore", json!({"memory": told})).await;
    assert!(alone.is_err(), "{alone:?}");

    env.call("core_restore", json!({"memory": series})).await?;
    assert_eq!(ids(&env.read(LIST).await?), [&told]);
    env.call("core_restore", json!({"memory": told})).await?;
    assert_eq!(ids(&env.read(LIST).await?), Vec::<&str>::new());
    env.shutdown().await;
    Ok(())
}

/// Whoever signed in with one role and has another by now, or none, is shown what they
/// could restore and nothing else, whether they ask for the space or for everything.
#[tokio::test]
async fn only_who_may_restore_it_sees_what_was_forgotten() -> TestResult {
    let (group, admin) = (OwnerId::from(GroupId::new(Uuid::now_v7())), user());
    let env = Env::telling("proxiima_forgotten_roles", group, admin, test_embedding()).await?;
    let fact = env.remember("walnut order").await?;
    let plan = env.derive("the table is made of walnut", &fact).await?;
    let (version, series) = env.finished_goal("repair the stove").await?;
    let forgotten = [&fact, &plan, &series];
    for id in [&fact, &plan, &version] {
        env.forget(id).await?;
    }
    for sealed in Relation::ALL {
        for stored in Relation::ALL.map(Some).into_iter().chain([None]) {
            let person = user();
            let authz = env.stored_in(person, group, sealed.role()).await?;
            match stored {
                Some(relation) => env.store_relation(person, group, relation).await?,
                None => env.revoke(&authz).await?,
            }
            let everywhere = env.read_as_member(person, &authz, LIST).await?;
            let of_group = format!("{LIST}?space={group}");
            let of_group = env.read_as_member(person, &authz, &of_group).await?;
            assert_eq!(of_group["forgotten"], everywhere["forgotten"]);
            for id in forgotten {
                let restores = env.restores(person, &authz, id).await?;
                let listed = ids(&everywhere).contains(&id.as_str());
                assert_eq!(listed, restores, "{sealed:?}, now {stored:?}: {everywhere}");
            }
        }
    }
    let stranger = user();
    let elsewhere = env.read_as(stranger, LIST).await?;
    assert_eq!(ids(&elsewhere), Vec::<&str>::new());
    let of_group = format!("{LIST}?space={group}");
    assert!(env.read_as(stranger, &of_group).await.is_err());
    env.shutdown().await;
    Ok(())
}

/// What the host keeps a caller from forgetting stays, and what it keeps them from
/// restoring is not listed for them, whether it keeps
/// the memories, the Goals, the writes of the restore or the restore itself, and the host
/// is told of no restore nobody asked for.
#[tokio::test]
async fn what_the_host_keeps_from_a_restore_is_not_listed() -> TestResult {
    let person = user();
    let prefix = "proxiima_forgotten_kept";
    let env = Env::telling_in::<KeepingApp>(prefix, person, person, test_embedding()).await?;
    let fact = env.remember("walnut order").await?;
    let (version, series) = env.finished_goal("repair the stove").await?;
    let keep = |kept: &[Kept]| {
        let mut all = KEPT.lock().expect("what is kept");
        all.retain(|(space, _)| *space != person);
        all.extend(kept.iter().map(|what| (person, *what)));
    };
    for (id, kept) in [(&fact, Kept::MemoryWrites), (&version, Kept::GoalWrites)] {
        keep(&[kept]);
        let refused = env.call("core_forget", json!({"memory": id})).await;
        assert!(refused.is_err(), "{kept:?}: {refused:?}");
        keep(&[]);
        env.forget(id).await?;
    }
    for kept in [
        &[][..],
        &[Kept::MemoryWrites],
        &[Kept::GoalWrites],
        &[Kept::MemoryWrites, Kept::GoalWrites],
        &[Kept::WritesOfRestore],
        &[Kept::RestoreTool],
    ] {
        keep(kept);
        let told = || {
            let told = TOLD.lock().expect("what is told");
            told.iter().filter(|space| **space == person).count()
        };
        let before = told();
        let list = env.read(LIST).await?;
        assert_eq!(told(), before, "a look asks for no write");
        for id in [&fact, &series] {
            keep(kept);
            let ask = json!({"memory": id});
            let restores = env.call("core_restore", ask).await.is_ok();
            let listed = ids(&list).contains(&id.as_str());
            assert_eq!(listed, restores, "{kept:?}: {list}");
            if restores {
                keep(&[]);
                env.forget(id).await?;
            }
        }
    }
    env.shutdown().await;
    Ok(())
}

/// A caller whose tools leave out the restore is shown nothing to restore.
#[tokio::test]
async fn without_the_restore_tool_nothing_is_listed() -> TestResult {
    let person = user();
    let env = Env::telling("proxiima_forgotten_tools", person, person, test_embedding()).await?;
    let fact = env.remember("walnut order").await?;
    env.forget(&fact).await?;
    for (tools, listed) in [
        (&["resource:memory-forgotten"][..], &[][..]),
        (
            &["resource:memory-forgotten", "core_restore"],
            &[fact.as_str()],
        ),
    ] {
        let authz = AuthzContext::for_subject(person.as_user(), AuthPath::HostBearer);
        let authz = verified(authz.with_tool_scope(palette_of(tools)));
        let list = env.read_as_member(person, &authz, LIST).await?;
        assert_eq!(ids(&list), listed, "{tools:?}");
    }
    env.shutdown().await;
    Ok(())
}

/// The list tells of one moment: a member who is removed, and a note forgotten or erased,
/// while it is read change nothing in it.
#[tokio::test]
async fn the_list_tells_of_one_moment() -> TestResult {
    let (group, admin) = (OwnerId::from(GroupId::new(Uuid::now_v7())), user());
    // Without an embedding and an outbox, nobody but the list waits for the locks below.
    let env = Env::in_owner("proxiima_forgotten_moment", group, admin).await?;
    let walnut = env.remember("walnut order").await?;
    let oak = env.remember("oak order").await?;
    let later = env.remember("said when the member had left").await?;
    for id in [&oak, &walnut] {
        env.forget(id).await?;
    }
    let person = user();
    let authz = env.stored_in(person, group, Role::editor()).await?;
    let pool = env.admin().await?;

    let mut others = pool.begin().await?;
    sqlx::query("LOCK TABLE proxiima_core.agent_note_v1 IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *others)
        .await?;
    let erase = async {
        waits_for_a_lock(&pool).await?;
        for part in [
            "DELETE FROM proxiima_core.agent_note_v1 WHERE t = $1",
            "DELETE FROM proxiima_core.memory WHERE t = $1",
        ] {
            sqlx::query(part)
                .bind(Uuid::parse_str(&walnut)?)
                .execute(&mut *others)
                .await?;
        }
        TestResult::Ok(others.commit().await?)
    };
    let (list, erased) = tokio::join!(env.read_as_member(person, &authz, LIST), erase);
    erased?;
    let list = list?;
    assert_eq!(ids(&list), [&walnut, &oak], "{list}");
    assert_eq!(titles(&list), ["walnut order", "oak order"], "{list}");

    let mut others = pool.begin().await?;
    sqlx::query("LOCK TABLE proxiima_core.memory IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *others)
        .await?;
    let forget = async {
        waits_for_a_lock(&pool).await?;
        proxiima_storage_pg::remove_group_member(&mut others, group.as_group(), person).await?;
        sqlx::query("UPDATE proxiima_core.memory SET forgotten_at = now() WHERE t = $1")
            .bind(Uuid::parse_str(&later)?)
            .execute(&mut *others)
            .await?;
        TestResult::Ok(others.commit().await?)
    };
    let (list, forgotten) = tokio::join!(env.read_as_member(person, &authz, LIST), forget);
    forgotten?;
    let list = list?;
    assert_eq!(ids(&list), [&oak], "{list}");
    let list = env.read_as_member(person, &authz, LIST).await?;
    assert_eq!(ids(&list), Vec::<&str>::new(), "{list}");
    pool.close().await;
    env.shutdown().await;
    Ok(())
}

async fn waits_for_a_lock(pool: &sqlx::PgPool) -> TestResult {
    for _ in 0..500 {
        if super::erased_conversations::waiting_locks(pool).await? > 0 {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    Err("nobody waits for a lock".into())
}
