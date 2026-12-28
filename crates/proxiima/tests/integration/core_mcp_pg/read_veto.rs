//! #479 item 1: a host read veto hides an owner from every read path, not
//! only from search. By-id reads, batch reads, lineage, recall, think and
//! the write-path citation check all go through the one read gate, and a
//! vetoed owner's memory reads exactly like one that does not exist.

use super::*;
use proxiima::spiice::{AuthorizationHook, AuthzInput, AuthzOperation, AuthzOutcome, AuthzVeto};
use std::sync::Mutex;

/// Owners the hook vetoes every `Read` on. Each test uses fresh owners, so
/// the shared statics never mix two tests' decisions.
static VETOED: Mutex<Vec<OwnerId>> = Mutex::new(Vec::new());
/// Owners the hook vetoes a `Read` on when the named tool makes it.
static VETOED_TO_TOOL: Mutex<Vec<(OwnerId, &'static str)>> = Mutex::new(Vec::new());
/// Every `Read` decision the observers saw: `(resolved owner, outcome)`.
static READ_EVENTS: Mutex<Vec<(OwnerId, AuthzOutcome)>> = Mutex::new(Vec::new());

#[derive(Debug)]
struct ReadVetoHook;

impl AuthorizationHook for ReadVetoHook {
    fn veto(&self, input: &AuthzInput<'_>) -> Result<(), AuthzVeto> {
        let tool = input.authz.invoking_tool().map(|tool| tool.name);
        let vetoed = VETOED.lock().expect("veto set").contains(input.resolved)
            || tool.is_some_and(|tool| {
                let to_tool = VETOED_TO_TOOL.lock().expect("tool veto set");
                to_tool.contains(&(*input.resolved, tool))
            });
        if vetoed && matches!(input.operation, AuthzOperation::Read { .. }) {
            return Err(AuthzVeto("host veto on this owner".into()));
        }
        Ok(())
    }

    fn observe(&self, input: &AuthzInput<'_>, outcome: AuthzOutcome) {
        if matches!(input.operation, AuthzOperation::Read { .. }) {
            READ_EVENTS
                .lock()
                .expect("read events")
                .push((*input.resolved, outcome));
        }
    }
}

struct ReadVetoApp;

impl SpiiceBundle for ReadVetoApp {
    fn register(registry: &mut SpiiceRegistry) -> Result<(), proxiima_core::SpiiceRegistryError> {
        registry.add_authorization_hook(Arc::new(ReadVetoHook));
        Ok(())
    }

    fn migrators() -> Vec<NamedMigrator> {
        Vec::new()
    }
}

impl SpiiceApp for ReadVetoApp {
    fn app_info() -> AppInfo {
        AppInfo {
            id: "read-veto-test",
            title: "Read Veto Test",
            version: "1",
        }
    }
}

fn handles(rows: &serde_json::Value, list: &str, field: &str) -> Vec<String> {
    rows[list]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|row| row[field].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// A well-formed local memory id that names nothing: `existing` with its
/// random tail flipped, so the timestamp and the store number (bytes 10-11)
/// still say "this store" and no remote lookup is involved.
fn absent_local_id(existing: &str) -> Result<String, uuid::Error> {
    let mut bytes = *existing.parse::<Uuid>()?.as_bytes();
    for byte in &mut bytes[12..] {
        *byte ^= 0xff;
    }
    Ok(Uuid::from_bytes(bytes).to_string())
}

/// What a caller can observe of a failed call: its kind and its text, with
/// the one id it named replaced, so a vetoed id and an absent id compare
/// equal iff they are indistinguishable.
fn observed(err: &CoreMcpError, id: &str) -> String {
    format!("{err:?}").replace(id, "<id>")
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one fixture, every read path, control then veto
async fn a_host_read_veto_hides_an_owner_from_every_read_and_citation_path() {
    let split_db = clone_split_core_db("proxiima_core_read_veto")
        .await
        .expect("PG required for tests");
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );

    let result: Result<(), Box<dyn std::error::Error>> = async {
        let personal = OwnerId::from(UserId::new(Uuid::now_v7()));
        let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
        let built = Proxiima::<ReadVetoApp>::app()
            .configure(|b| {
                b.database_url(runtime_url.clone())
                    .store_number(0)
                    .platform_database_url(platform_url.clone())
                    .owner(personal)
                    .served_surface(proxiima_core::ServedSurface::All)
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let authz = super::stored(
            split_db.name(),
            space_authz(personal, vec![personal, group], Role::admin()),
        )
        .await?;
        let shared = server_issued_group_space_selector(&tools, authz.clone(), personal).await;
        let call = |name: &'static str, args: serde_json::Value| {
            call_test_model_tool(&tools, authz.clone(), personal, name, args)
        };
        let read = |uri: String| {
            let (tools, authz) = (&tools, authz.clone());
            async move { read_test_model_resource(tools, authz, personal, &uri).await }
        };

        let m_p = call(
            "core_remember",
            serde_json::json!({"space":"current","title":"veto personal fact",
                "body":"vetoneedle personal observation","tags":[]}),
        )
        .await?["handle"]
            .as_str()
            .ok_or("personal handle")?
            .to_owned();
        let m_gf = call(
            "core_remember",
            serde_json::json!({"space":shared.clone(),"title":"veto group fact",
                "body":"vetoneedle group observation","tags":[]}),
        )
        .await?["handle"]
            .as_str()
            .ok_or("group fact handle")?
            .to_owned();
        // The group abstraction is made from the personal fact: a lineage
        // edge mG -> mP that a descendants walk from mP follows.
        let m_g = call(
            "core_derive",
            serde_json::json!({"space":shared.clone(),"kind":"Abstraction",
                "title":"veto group pattern","body":"vetoneedle group pattern",
                "tags":[],"source_handles":[m_p.clone()],"model_id":"test-model"}),
        )
        .await?["handle"]
            .as_str()
            .ok_or("group abstraction handle")?
            .to_owned();
        // A turn said at one instant in both spaces.
        let said = |space: serde_json::Value, conversation: &str| {
            call(
                "core_record_utterance",
                serde_json::json!({"space":space,"conversation_id":conversation,
                    "speaker":"user","text":"vetoneedle said aloud",
                    "observed_at":"2026-11-02T08:15:00Z"}),
            )
        };
        let turn_p = said(serde_json::json!("current"), "codex/personal").await?["handle"]
            .as_str()
            .ok_or("personal turn")?
            .to_owned();
        let turn_g = said(serde_json::json!(shared.clone()), "codex/group").await?["handle"]
            .as_str()
            .ok_or("group turn")?
            .to_owned();
        let everywhere =
            serde_json::json!({"query":"vetoneedle","mode":"lexical","all_spaces":true,"limit":10});
        let turns_apart =
            |page: &serde_json::Value| handles(&page["conversations"], "turns", "memory");
        let absent = absent_local_id(&m_p)?;

        let lineage_uri =
            format!("proxiima://memory/{m_p}/lineage?direction=descendants&depth=3&limit=50");
        // A question asks every readable space; subject cues read sketches
        // through the read set.
        let question = serde_json::json!({"query":"vetoneedle"});
        let recall_args = serde_json::json!({"subjects":[m_p.clone(), m_gf.clone()],"limit":16});
        let think_args = serde_json::json!({"seeds":[m_p.clone()],"direction":"descendants",
            "depth":2,"limit":16});
        let think_handles = |page: &serde_json::Value| handles(page, "visits", "handle");
        let recall_handles = |page: &serde_json::Value| handles(page, "sketches", "handle");

        let lists_of_the_group =
            ["memories/counts", "goals"].map(|list| format!("proxiima://{list}?space={shared}"));

        // Control: without the veto every path reaches the group's memories,
        // so the assertions below are about the veto and not the fixture.
        let mut control = turns_apart(&call("core_search_memories", everywhere.clone()).await?);
        control.sort();
        assert_eq!(control, [turn_p.clone(), turn_g.clone()]);
        assert_eq!(
            read(format!("proxiima://memory/{m_g}")).await?["memory"],
            m_g
        );
        for list in &lists_of_the_group {
            read(list.clone()).await?;
        }
        let both = read(format!("proxiima://memories?ids={m_p},{m_g}")).await?;
        assert_eq!(handles(&both, "memories", "memory").len(), 2, "{both}");
        let lineage = read(lineage_uri.clone()).await?;
        assert!(
            handles(&lineage, "nodes", "memory").contains(&m_g),
            "{lineage}"
        );
        let recall = call("core_recall", recall_args.clone()).await?;
        assert!(recall_handles(&recall).contains(&m_gf), "{recall}");
        let asked = call("core_recall", question.clone()).await?;
        assert!(recall_handles(&asked).contains(&m_gf), "{asked}");
        assert!(asked.to_string().contains(&turn_g), "{asked}");
        let think = call("core_think", think_args.clone()).await?;
        assert!(think_handles(&think).contains(&m_g), "{think}");
        call(
            "core_derive",
            serde_json::json!({"space":"current","kind":"Abstraction",
                "title":"control citation","body":"cites the group fact","tags":[],
                "source_handles":[m_gf.clone()],"model_id":"test-model",
                "idempotency_key":"read-veto-control-citation"}),
        )
        .await?;

        // Veto every read on the group.
        VETOED.lock().expect("veto set").push(group);
        let events_from = READ_EVENTS.lock().expect("read events").len();

        // 1. Search: refused over the group, and the group's memories are
        // absent from an unscoped search (regression guard; already gated).
        let scoped = call(
            "core_search_memories",
            serde_json::json!({"query":"vetoneedle","mode":"lexical","spaces":[shared.clone()],
                "limit":10}),
        )
        .await;
        assert!(
            scoped.is_err(),
            "search over a vetoed space is refused: {scoped:?}"
        );
        let unscoped = call(
            "core_search_memories",
            serde_json::json!({"query":"vetoneedle","mode":"lexical","limit":10}),
        )
        .await?;
        let hits = handles(&unscoped, "memories", "memory");
        assert!(!hits.contains(&m_g) && !hits.contains(&m_gf), "{unscoped}");
        // Over every space, the group's turn stands in neither list.
        let all = call("core_search_memories", everywhere).await?;
        assert_eq!(turns_apart(&all), [turn_p], "{all}");
        assert!(!all.to_string().contains(&turn_g), "{all}");
        let asked = call(
            "core_recall",
            serde_json::json!({"query":"vetoneedle","space":shared.clone()}),
        )
        .await;
        assert!(asked.is_err(), "recall over a vetoed space: {asked:?}");
        for list in &lists_of_the_group {
            let asked = read(list.clone()).await.expect_err("a vetoed space");
            assert_eq!(asked.kind(), CoreMcpErrorKind::InvalidRequest, "{asked:?}");
        }

        // 2. By-id read: identical to an id that does not exist.
        let vetoed = read(format!("proxiima://memory/{m_g}"))
            .await
            .expect_err("a vetoed memory is not returned");
        let missing = read(format!("proxiima://memory/{absent}"))
            .await
            .expect_err("an absent memory is not returned");
        assert_eq!(observed(&vetoed, &m_g), observed(&missing, &absent));

        // 3. Batch read: the vetoed id is reported exactly like a missing one.
        let batch = read(format!("proxiima://memories?ids={m_p},{m_g}")).await?;
        assert_eq!(
            handles(&batch, "memories", "memory"),
            vec![m_p.clone()],
            "{batch}"
        );
        assert_eq!(
            batch["missing"],
            serde_json::json!([m_g.clone()]),
            "{batch}"
        );
        let batch_absent = read(format!("proxiima://memories?ids={m_p},{absent}")).await?;
        assert_eq!(
            batch.to_string().replace(&m_g, "<id>"),
            batch_absent.to_string().replace(&absent, "<id>"),
        );

        // 4. Lineage from the personal fact no longer reaches the group.
        let lineage = read(lineage_uri).await?;
        assert!(!lineage.to_string().contains(&m_g), "{lineage}");

        // 5. Recall and think never surface the group's memories.
        let recall = call("core_recall", recall_args).await?;
        let recalled = recall_handles(&recall);
        assert!(
            !recalled.contains(&m_g) && !recalled.contains(&m_gf),
            "{recall}"
        );
        assert!(
            recalled.contains(&m_p),
            "the personal fact is still recalled: {recall}"
        );
        let asked = call("core_recall", question).await?;
        assert_eq!(recall_handles(&asked), vec![m_p.clone()], "{asked}");
        assert!(!asked.to_string().contains(&turn_g), "{asked}");
        let think = call("core_think", think_args).await?;
        assert!(!think.to_string().contains(&m_g), "{think}");

        // 6. A write citing the vetoed memory fails exactly like citing an
        // id that does not exist.
        let cite = |source: String, key: &'static str| {
            call(
                "core_derive",
                serde_json::json!({"space":"current","kind":"Abstraction",
                    "title":"vetoed citation","body":"cites a hidden fact","tags":[],
                    "source_handles":[source],"model_id":"test-model","idempotency_key":key}),
            )
        };
        let cited_vetoed = cite(m_gf.clone(), "read-veto-cite-vetoed")
            .await
            .expect_err("citing a vetoed memory is refused");
        let cited_absent = cite(absent.clone(), "read-veto-cite-absent")
            .await
            .expect_err("citing an absent memory is refused");
        assert_eq!(
            observed(&cited_vetoed, &m_gf),
            observed(&cited_absent, &absent)
        );
        assert!(
            cited_vetoed
                .to_string()
                .ends_with(&format!("memory {m_gf} not found")),
            "{cited_vetoed:?}"
        );

        // 7. The observers saw the denials, and never an allow on the group.
        let events = READ_EVENTS.lock().expect("read events")[events_from..].to_vec();
        assert!(
            events.contains(&(group, AuthzOutcome::DeniedVeto)),
            "{events:?}"
        );
        assert!(
            !events.contains(&(group, AuthzOutcome::Allowed)),
            "{events:?}"
        );

        VETOED
            .lock()
            .expect("veto set")
            .retain(|owner| *owner != group);
        built.shutdown().await;
        Ok(())
    }
    .await;

    result.expect("read veto integration test failed");
}

/// `Proxiima.Goals.mayDeclareEvidence`: a pause and an achieve without a
/// list declare no evidence, so a host veto on evidence the Goal already
/// cites refuses neither. Their rows pin nothing, the head still lists the
/// vetoed id, and the caller still cannot read it.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one story: cite, veto, pause, achieve, read"
)]
async fn a_read_veto_on_cited_evidence_refuses_no_lifecycle_change() {
    let split_db = clone_split_core_db("proxiima_core_read_veto_goal")
        .await
        .expect("PG required for tests");
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );

    let result: Result<(), Box<dyn std::error::Error>> = async {
        let admin_pool = sqlx::PgPool::connect(&db_url(split_db.name())).await?;
        let personal = OwnerId::from(UserId::new(Uuid::now_v7()));
        let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
        let built = Proxiima::<ReadVetoApp>::app()
            .configure(|b| {
                b.database_url(runtime_url.clone())
                    .store_number(0)
                    .platform_database_url(platform_url.clone())
                    .owner(personal)
                    .served_surface(proxiima_core::ServedSurface::All)
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let authz = super::stored(
            split_db.name(),
            space_authz(personal, vec![personal, group], Role::admin()),
        )
        .await?;
        let shared = server_issued_group_space_selector(&tools, authz.clone(), personal).await;
        let call = |name: &'static str, args: serde_json::Value| {
            call_test_model_tool(&tools, authz.clone(), personal, name, args)
        };
        let handle = |out: &serde_json::Value| -> Result<String, &'static str> {
            out["handle"].as_str().map(str::to_owned).ok_or("handle")
        };
        let evidence = handle(
            &call(
                "core_remember",
                serde_json::json!({"space":shared,"title":"cited group fact",
                    "body":"the group's basis","tags":[]}),
            )
            .await?,
        )?;
        let set = handle(
            &call(
                "core_goal",
                serde_json::json!({"action":"set","schema_id":"core/simple-text-v1",
                    "title":"vetoed basis","text":"vetoed basis","body":{},
                    "evidence":[evidence.clone()],"idempotency_key":"veto-goal-set"}),
            )
            .await?,
        )?;

        VETOED.lock().expect("veto set").push(group);
        let paused = call(
            "core_goal",
            serde_json::json!({"action":"pause","goal":set,"pending":"keep",
                "reason":"the basis is hidden","idempotency_key":"veto-goal-pause"}),
        )
        .await?;
        let resumed = call(
            "core_goal",
            serde_json::json!({"action":"resume","goal":paused["handle"],
                "idempotency_key":"veto-goal-resume"}),
        )
        .await?;
        let achieved = call(
            "core_goal",
            serde_json::json!({"action":"mark_achieved","goal":resumed["handle"],
                "idempotency_key":"veto-goal-achieve"}),
        )
        .await?;

        for version in [&paused, &resumed, &achieved] {
            assert_eq!(version["edge_count"], 0, "{version}");
            let row: Vec<Uuid> =
                sqlx::query_scalar("SELECT evidence_t FROM proxiima_core.goal WHERE t = $1")
                    .bind(handle(version)?.parse::<Uuid>()?)
                    .fetch_one(&admin_pool)
                    .await?;
            assert!(row.is_empty(), "a lifecycle row pins nothing: {row:?}");
        }
        let head = read_test_model_resource(
            &tools,
            authz.clone(),
            personal,
            &format!("proxiima://goal/{}", handle(&achieved)?),
        )
        .await?;
        assert_eq!(head["state"], "Achieved", "{head}");
        assert_eq!(head["evidence"], serde_json::json!([evidence]), "{head}");
        read_test_model_resource(
            &tools,
            authz.clone(),
            personal,
            &format!("proxiima://memory/{evidence}"),
        )
        .await
        .expect_err("the vetoed evidence is not returned");

        VETOED
            .lock()
            .expect("veto set")
            .retain(|owner| *owner != group);
        built.shutdown().await;
        Ok(())
    }
    .await;

    result.expect("read veto over goal evidence test failed");
}

/// A veto on a space closes its conversations from both ways in.
#[tokio::test]
async fn a_host_read_veto_closes_a_spaces_conversations() {
    let split_db = clone_split_core_db("proxiima_core_conversation_veto")
        .await
        .expect("PG required for tests");
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );

    let result: Result<(), Box<dyn std::error::Error>> = async {
        let personal = OwnerId::from(UserId::new(Uuid::now_v7()));
        let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
        let built = Proxiima::<ReadVetoApp>::app()
            .configure(|b| {
                b.database_url(runtime_url.clone())
                    .store_number(0)
                    .platform_database_url(platform_url.clone())
                    .owner(personal)
                    .served_surface(proxiima_core::ServedSurface::All)
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let authz = super::stored(
            split_db.name(),
            space_authz(personal, vec![personal, group], Role::admin()),
        )
        .await?;
        let shared = server_issued_group_space_selector(&tools, authz.clone(), personal).await;
        let turn = call_test_model_tool(
            &tools,
            authz.clone(),
            personal,
            "core_record_utterance",
            serde_json::json!({"space": shared.clone(), "conversation_id": "vetoed-walk",
                "speaker": "user", "text": "said in the group"}),
        )
        .await?["handle"]
            .as_str()
            .ok_or("handle")?
            .to_owned();
        let read = |uri: String| {
            let (tools, authz) = (&tools, authz.clone());
            async move { read_test_model_resource(tools, authz, personal, &uri).await }
        };
        let by_id = format!("proxiima://conversation?id=vetoed-walk&space={shared}");
        let from = |memory: &str| format!("proxiima://conversation?from={memory}");
        for uri in [by_id.clone(), from(&turn)] {
            let page = read(uri).await?;
            assert_eq!(handles(&page, "turns", "memory"), [turn.as_str()], "{page}");
        }

        VETOED.lock().expect("veto set").push(group);
        assert!(read(by_id).await.is_err(), "a vetoed space is refused");
        let absent = absent_local_id(&turn)?;
        let vetoed = read(from(&turn))
            .await
            .expect_err("a vetoed turn is no start");
        let missing = read(from(&absent))
            .await
            .expect_err("an absent turn is no start");
        assert_eq!(observed(&vetoed, &turn), observed(&missing, &absent));

        built.shutdown().await;
        Ok(())
    }
    .await;

    result.expect("conversation veto test failed");
}

/// A recall of Goals finds none of a withheld space. A withheld current space
/// refuses a recall of Goals alone, which asks it for its Perspectives; a
/// recall of everything still finds the other spaces' Goals.
#[tokio::test]
async fn a_host_read_veto_hides_a_spaces_goals_alone() {
    let split_db = clone_split_core_db("proxiima_core_goal_veto")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let personal = OwnerId::from(UserId::new(Uuid::now_v7()));
        let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
        let built = Proxiima::<ReadVetoApp>::app()
            .configure(|b| {
                b.database_url(split_db.runtime_url().to_owned())
                    .store_number(0)
                    .platform_database_url(split_db.platform_url().to_owned())
                    .owner(personal)
                    .served_surface(proxiima_core::ServedSurface::All)
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let authz = super::stored(
            split_db.name(),
            space_authz(personal, vec![personal, group], Role::admin()),
        )
        .await?;
        let shared = server_issued_group_space_selector(&tools, authz.clone(), personal).await;
        let call = |name: &'static str, args: serde_json::Value| {
            call_test_model_tool(&tools, authz.clone(), personal, name, args)
        };
        let mut goals = Vec::new();
        for space in ["current", shared.as_str()] {
            let set = call(
                "core_goal",
                serde_json::json!({"action": "set", "schema_id": "core/simple-text-v1",
                    "title": "mend the gate", "text": "before winter", "space": space}),
            )
            .await?;
            goals.push(set["handle"].as_str().ok_or("handle")?.to_owned());
        }
        let asked = serde_json::json!({"query": "gate", "kind": "Goal"});
        let recalled = async || -> Result<Vec<String>, CoreMcpError> {
            let answer = call("core_recall", asked.clone()).await?;
            Ok(handles(&answer, "sketches", "handle"))
        };
        assert_eq!(recalled().await?, [goals[1].clone(), goals[0].clone()]);

        VETOED.lock().expect("veto set").push(group);
        assert_eq!(recalled().await?, [goals[0].clone()]);

        {
            let mut vetoed = VETOED.lock().expect("veto set");
            vetoed.retain(|owner| *owner != group);
            vetoed.push(personal);
        }
        let refused = recalled().await.expect_err("the current space is withheld");
        assert_eq!(
            refused.kind(),
            CoreMcpErrorKind::InvalidRequest,
            "{refused:?}"
        );
        let everything = serde_json::json!({"query": "gate"});
        let everything = call("core_recall", everything).await?;
        assert_eq!(
            handles(&everything, "sketches", "handle"),
            [goals[1].clone()]
        );

        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("goal veto test failed");
}

/// A Goal version of a vetoed space is no other name of its Goal: a write that
/// takes a Goal's series answers it as an absent id.
#[tokio::test]
async fn a_host_read_veto_keeps_a_goal_version_from_naming_its_goal() {
    let split_db = clone_split_core_db("proxiima_core_goal_version_veto")
        .await
        .expect("PG required for tests");
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );

    let result: Result<(), Box<dyn std::error::Error>> = async {
        let personal = OwnerId::from(UserId::new(Uuid::now_v7()));
        let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
        let built = Proxiima::<ReadVetoApp>::app()
            .configure(|b| {
                b.database_url(runtime_url.clone())
                    .store_number(0)
                    .platform_database_url(platform_url.clone())
                    .owner(personal)
                    .served_surface(proxiima_core::ServedSurface::All)
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let authz = super::stored(
            split_db.name(),
            space_authz(personal, vec![personal, group], Role::admin()),
        )
        .await?;
        let shared = server_issued_group_space_selector(&tools, authz.clone(), personal).await;
        let call = |args| call_test_model_tool(&tools, authz.clone(), personal, "core_goal", args);
        let waiting_on = |goal: &str| {
            call(
                serde_json::json!({"action": "set", "schema_id": "core/simple-text-v1",
                "space": shared, "title": "waits", "text": "waits", "prerequisites": [goal]}),
            )
        };
        let share = |goal: &str| {
            call(
                serde_json::json!({"action": "grant_access", "goal_handle": goal,
                "subject": Uuid::now_v7(), "read_ceiling": "None", "write_ceiling": "None"}),
            )
        };
        let goal = call(
            serde_json::json!({"action": "set", "schema_id": "core/simple-text-v1",
            "space": shared, "title": "first", "text": "first"}),
        )
        .await?;
        let (version, series) = (
            goal["handle"].as_str().ok_or("handle")?,
            goal["goal_handle"].as_str().ok_or("goal_handle")?,
        );
        waiting_on(version).await?;
        share(version).await?;

        // Closed to the calling tool alone: the lookup asks as that tool.
        VETOED_TO_TOOL
            .lock()
            .expect("tool veto set")
            .push((group, "core_goal"));
        // The series still names the Goal, so only the lookup is closed.
        waiting_on(series).await?;
        share(series).await?;
        let absent = absent_local_id(version)?;
        for (vetoed, missing) in [
            (waiting_on(version).await, waiting_on(&absent).await),
            (share(version).await, share(&absent).await),
        ] {
            assert_eq!(
                observed(&vetoed.expect_err("a vetoed version"), version),
                observed(&missing.expect_err("an absent version"), &absent)
            );
        }

        built.shutdown().await;
        Ok(())
    }
    .await;

    result.expect("goal version veto test failed");
}
