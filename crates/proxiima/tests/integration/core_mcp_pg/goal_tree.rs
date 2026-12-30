//! Goal closure and child ordering through MCP.

use super::goal_evidence_kinds::{Env, handle_of};

// `Proxiima.Goals.GoalState.isOpen`.
#[tokio::test]
async fn mark_achieved_on_a_parent_waits_for_its_children() {
    let env = Env::new("proxiima_goal_tree_mcp")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let fact = env.remember("tree fact").await?;
        let target = env.interpret("tree target", &fact).await?;
        let parent = handle_of(&env.set_goal(&[&fact], &target, "tree-parent").await?)?;
        let out = env
            .decompose_goal(&parent, &[&[&fact], &[&fact]], &target, "tree-children")
            .await?;
        let children: Vec<String> = out["children"]
            .as_array()
            .ok_or("children")?
            .iter()
            .map(handle_of)
            .collect::<Result<_, _>>()?;
        let achieve = |goal: String, key: &'static str| {
            env.call(
                "core_goal",
                serde_json::json!({
                    "action": "mark_achieved", "goal": goal,
                    "evidence": [fact.clone()], "idempotency_key": key,
                }),
            )
        };
        let refused = achieve(parent.clone(), "tree-parent-early")
            .await
            .expect_err("a parent with open children is refused");
        let text = refused.to_string();
        assert!(text.contains("InvalidArgument"), "{text}");
        assert!(text.contains("goal has open children: "), "{text}");
        for child in &children {
            assert!(text.contains(child.as_str()), "{child} not named: {text}");
        }
        achieve(children[0].clone(), "tree-child-0").await?;
        achieve(children[1].clone(), "tree-child-1").await?;
        achieve(parent, "tree-parent-done").await?;
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("mark_achieved waits for children");
}

/// T7: `core_goal abandon` on a parent with open children is
/// refused as `InvalidArgument` naming them; once they are abandoned, the
/// parent is.
// `Proxiima.Goals.GoalState.isOpen`.
#[tokio::test]
async fn abandon_on_a_parent_waits_for_its_children() {
    let env = Env::new("proxiima_goal_tree_abandon_mcp")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let fact = env.remember("abandon fact").await?;
        let target = env.interpret("abandon target", &fact).await?;
        let parent = handle_of(&env.set_goal(&[&fact], &target, "abandon-parent").await?)?;
        let out = env
            .decompose_goal(&parent, &[&[&fact], &[&fact]], &target, "abandon-children")
            .await?;
        let children: Vec<String> = out["children"]
            .as_array()
            .ok_or("children")?
            .iter()
            .map(handle_of)
            .collect::<Result<_, _>>()?;
        let abandon = |goal: String, key: &'static str| {
            env.call(
                "core_goal",
                serde_json::json!({
                    "action": "abandon", "goal": goal,
                    "idempotency_key": key,
                }),
            )
        };
        let refused = match abandon(parent.clone(), "abandon-parent-early").await {
            Ok(out) => return Err(format!("a parent with open children is refused: {out}").into()),
            Err(e) => e.to_string(),
        };
        assert!(refused.contains("InvalidArgument"), "{refused}");
        assert!(refused.contains("goal has open children: "), "{refused}");
        for child in &children {
            assert!(
                refused.contains(child.as_str()),
                "{child} not named: {refused}"
            );
        }
        // A pause must say what happens to queued work, so agents say it here too.
        let saying_so = serde_json::json!({"action": "abandon", "goal": children[0],
            "pending": "discard", "idempotency_key": "abandon-child-0"});
        let ended = env.call("core_goal", saying_so).await?;
        let replay = abandon(children[0].clone(), "abandon-child-0").await?;
        assert_eq!(replay["idempotent_replay"], true, "{replay}");
        assert_eq!(replay["handle"], ended["handle"]);
        abandon(children[1].clone(), "abandon-child-1").await?;
        abandon(parent, "abandon-parent-done").await?;
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("abandon waits for children");
}

/// #515 M1: `abandon` on a Paused goal is one write: no Active
/// version between, it replays, and abandoning the result again is refused.
// `Proxiima.Goals.lifecycle`.
#[tokio::test]
async fn abandon_on_a_paused_goal_is_one_write() {
    let env = Env::new("proxiima_goal_paused_abandon_mcp")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let fact = env.remember("paused fact").await?;
        let target = env.interpret("paused target", &fact).await?;
        let g = handle_of(&env.set_goal(&[&fact], &target, "m1-set").await?)?;
        let step = |goal: String, action: &'static str, key: &'static str| {
            let mut args = serde_json::json!({
                "action": action, "goal": goal,
                "idempotency_key": key,
            });
            if action == "pause" {
                args["pending"] = serde_json::json!("keep");
                args["reason"] = serde_json::json!("blocked");
            }
            env.call("core_goal", args)
        };
        let paused = handle_of(&step(g.clone(), "pause", "m1-pause").await?)?;
        let out = step(paused.clone(), "abandon", "m1-abandon").await?;
        assert_eq!(out["idempotent_replay"], false, "{out}");
        let abandoned = handle_of(&out)?;
        let id = |h: &str| uuid::Uuid::parse_str(h);
        assert_eq!(
            env.history_of(&g).await?,
            vec![
                ("Active".to_owned(), id(&g)?),
                ("Paused".to_owned(), id(&paused)?),
                ("Abandoned".to_owned(), id(&abandoned)?),
            ],
            "set, pause, abandon: no Active version between"
        );
        let replay = step(paused, "abandon", "m1-abandon").await?;
        assert_eq!(replay["idempotent_replay"], true, "{replay}");
        assert_eq!(handle_of(&replay)?, abandoned);
        let refused = match step(abandoned, "abandon", "m1-again").await {
            Ok(out) => return Err(format!("abandoning an Abandoned goal is refused: {out}").into()),
            Err(e) => e.to_string(),
        };
        eprintln!("M1 refusal: {refused}");
        assert!(
            refused.contains("invalid goal transition: Abandoned -> Abandoned"),
            "{refused}"
        );
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("abandon on a Paused goal");
}

/// Each lifecycle action refuses a head in the wrong state: resume an
/// Active goal, pause a Paused one, and resume or pause an Abandoned one.
// `Proxiima.Goals.lifecycle`.
#[tokio::test]
async fn each_lifecycle_action_refuses_a_head_in_the_wrong_state() {
    let env = Env::new("proxiima_goal_lifecycle_refusals_mcp")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let fact = env.remember("lifecycle fact").await?;
        let target = env.interpret("lifecycle target", &fact).await?;
        let active = handle_of(&env.set_goal(&[&fact], &target, "lc-set").await?)?;
        let step = |goal: String, action: &'static str, key: &'static str| {
            let mut args = serde_json::json!({
                "action": action, "goal": goal, "idempotency_key": key,
            });
            if action == "pause" {
                args["pending"] = serde_json::json!("discard");
                args["reason"] = serde_json::json!("blocked");
            }
            env.call("core_goal", args)
        };
        let refused =
            |goal: String, action: &'static str, key: &'static str, named: &'static str| {
                let call = step(goal, action, key);
                async move {
                    match call.await {
                        Ok(out) => Err(format!("{action} is refused: {out}")),
                        Err(e) => {
                            let text = e.to_string();
                            if text.contains(named) {
                                Ok(())
                            } else {
                                Err(format!("{action} names {named}: {text}"))
                            }
                        }
                    }
                }
            };
        refused(
            active.clone(),
            "resume",
            "lc-resume-active",
            "Active -> Active",
        )
        .await?;
        let paused = handle_of(&step(active, "pause", "lc-pause").await?)?;
        refused(
            paused.clone(),
            "pause",
            "lc-pause-paused",
            "Paused -> Paused",
        )
        .await?;
        let abandoned = handle_of(&step(paused, "abandon", "lc-abandon").await?)?;
        refused(
            abandoned.clone(),
            "resume",
            "lc-resume-abandoned",
            "Abandoned -> Active",
        )
        .await?;
        refused(
            abandoned,
            "pause",
            "lc-pause-abandoned",
            "Abandoned -> Paused",
        )
        .await?;
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("each lifecycle action refuses the wrong state");
}

/// #515 M2: a Paused parent with open children is refused like an Active
/// one; once the children are abandoned, the Paused parent is.
// `Proxiima.Goals.GoalState.isOpen`.
#[tokio::test]
async fn abandon_on_a_paused_parent_waits_for_its_children() {
    let env = Env::new("proxiima_goal_paused_parent_mcp")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let fact = env.remember("paused parent fact").await?;
        let target = env.interpret("paused parent target", &fact).await?;
        let parent = handle_of(&env.set_goal(&[&fact], &target, "m2-parent").await?)?;
        let out = env
            .decompose_goal(&parent, &[&[&fact], &[&fact]], &target, "m2-children")
            .await?;
        let children: Vec<String> = out["children"]
            .as_array()
            .ok_or("children")?
            .iter()
            .map(handle_of)
            .collect::<Result<_, _>>()?;
        let step = |goal: String, action: &'static str, key: &'static str| {
            let mut args = serde_json::json!({
                "action": action, "goal": goal,
                "idempotency_key": key,
            });
            if action == "pause" {
                args["pending"] = serde_json::json!("keep");
                args["reason"] = serde_json::json!("blocked");
            }
            env.call("core_goal", args)
        };
        let paused = handle_of(&step(parent, "pause", "m2-parent-pause").await?)?;
        let refused = match step(paused.clone(), "abandon", "m2-parent-early").await {
            Ok(out) => {
                return Err(format!("a Paused parent with open children is refused: {out}").into());
            }
            Err(e) => e.to_string(),
        };
        assert!(refused.contains("InvalidArgument"), "{refused}");
        assert!(refused.contains("goal has open children: "), "{refused}");
        for child in &children {
            assert!(
                refused.contains(child.as_str()),
                "{child} not named: {refused}"
            );
        }
        step(children[0].clone(), "abandon", "m2-child-0").await?;
        step(children[1].clone(), "abandon", "m2-child-1").await?;
        step(paused, "abandon", "m2-parent-done").await?;
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("abandon on a Paused parent waits for children");
}

type TestResult<T> = Result<T, Box<dyn std::error::Error>>;

/// A goal with one decomposed child and a work memory not yet bound to it.
struct Structure {
    /// The goal's series handle.
    goal: String,
    /// The child goal's series handle and its version id.
    child: String,
    child_version: String,
    /// The work memory's version id, its series handle and the series' head.
    work: String,
    series: String,
    work_head: String,
}

impl Structure {
    fn child_link(&self) -> Link<'_> {
        (&self.child, &self.child_version)
    }

    fn work_link(&self) -> Link<'_> {
        (&self.series, &self.work_head)
    }
}

async fn structure(env: &Env) -> TestResult<Structure> {
    let fact = env.remember("structure fact").await?;
    let target = env.interpret("structure target", &fact).await?;
    let parent = env.set_goal(&[&fact], &target, "structure-parent").await?;
    let decomposed = env
        .decompose_goal(
            handle_of(&parent)?.as_str(),
            &[&[&fact]],
            &target,
            "structure-child",
        )
        .await?;
    let work = env.remember("structure work").await?;
    Ok(Structure {
        goal: parent["goal_handle"]
            .as_str()
            .ok_or("goal_handle")?
            .to_owned(),
        child: decomposed["children"][0]["goal_handle"]
            .as_str()
            .ok_or("child goal_handle")?
            .to_owned(),
        child_version: handle_of(&decomposed["children"][0])?,
        series: series_of(env, &work).await?,
        work_head: work.clone(),
        work,
    })
}

/// The series handle of a memory version.
async fn series_of(env: &Env, version: &str) -> TestResult<String> {
    let admin = env.admin().await?;
    let handle: uuid::Uuid =
        sqlx::query_scalar("SELECT handle FROM proxiima_core.memory WHERE t = $1")
            .bind(uuid::Uuid::parse_str(version)?)
            .fetch_one(&admin)
            .await?;
    admin.close().await;
    Ok(handle.to_string())
}

async fn bind_work(env: &Env, goal: &str, series: &str) -> TestResult<()> {
    env.call(
        "core_goal",
        serde_json::json!({"action": "bind_work", "goal": goal, "memory": series}),
    )
    .await?;
    Ok(())
}

async fn read(env: &Env, uri: String) -> TestResult<serde_json::Value> {
    Ok(env.read_as(env.owner, &uri).await?)
}

/// Each link is a series handle with the head version its read returned.
fn assert_links(read: &serde_json::Value, children: &[Link], work: &[Link]) {
    let entries = |links: &[Link], kind: &str| {
        links
            .iter()
            .map(|(handle, head)| {
                let uri = if kind == "Goal" {
                    format!("proxiima://goal/{handle}")
                } else {
                    format!("proxiima://memory/{head}")
                };
                serde_json::json!({"handle": handle, "head": head, "uri": uri, "kind": kind})
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        read["children"],
        serde_json::json!(entries(children, "Goal")),
        "{read}"
    );
    assert_eq!(
        read["work"],
        serde_json::json!(entries(work, "Fact")),
        "{read}"
    );
}

type Link<'a> = (&'a str, &'a str);

/// `proxiima://goal/{id}` and its surroundings name the series decomposed from
/// the goal and the series bound to it with `core_goal bind_work`, on every
/// page of the surroundings.
#[tokio::test]
async fn a_goal_read_names_its_children_and_bound_work() {
    let env = Env::new("proxiima_goal_read_structure_mcp")
        .await
        .expect("PG required for tests");
    let result: TestResult<()> = async {
        let s = structure(&env).await?;
        let goal_uri = format!("proxiima://goal/{}", s.goal);
        assert_links(&read(&env, goal_uri.clone()).await?, &[s.child_link()], &[]);
        bind_work(&env, &s.goal, &s.series).await?;
        let goal = read(&env, goal_uri.clone()).await?;
        assert_links(&goal, &[s.child_link()], &[s.work_link()]);

        let first = read(&env, format!("{goal_uri}/surroundings?limit=1")).await?;
        assert_eq!(first["has_more"], true, "more than one pin: {first}");
        let cursor = first["next_cursor"].as_str().ok_or("next_cursor")?;
        let next = read(
            &env,
            format!("{goal_uri}/surroundings?limit=1&cursor={cursor}"),
        )
        .await?;
        for page in [&first, &next] {
            assert_links(page, &[s.child_link()], &[s.work_link()]);
        }

        let child = read(&env, format!("proxiima://goal/{}", s.child_version)).await?;
        assert_links(&child, &[], &[]);
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("a goal read names its children and bound work");
}

/// A series another owner holds is not the reader's, even when a binding row
/// names it. Goal rows are append-only, so another owner's child cannot be
/// forged here; the storage test covers children.
#[tokio::test]
async fn a_goal_read_leaves_out_a_series_another_owner_holds() {
    let env = Env::new("proxiima_goal_read_foreign_work_mcp")
        .await
        .expect("PG required for tests");
    let result: TestResult<()> = async {
        let s = structure(&env).await?;
        bind_work(&env, &s.goal, &s.series).await?;
        let stranger =
            proxiima_core::OwnerId::from(proxiima_core::UserId::new(uuid::Uuid::now_v7()));
        let foreign = handle_of(
            &env.call_as_with_role(
                stranger,
                proxiima_core::Role::admin(),
                "core_remember",
                serde_json::json!({"title": "foreign", "body": "foreign"}),
            )
            .await?,
        )?;
        let admin = env.admin().await?;
        sqlx::query(
            "INSERT INTO proxiima_core.goal_work_binding \
             (goal_handle, memory_handle, source_owner, source_generation, \
              controller_generation, bound_by) VALUES ($1, $2, $3, 0, 0, $3)",
        )
        .bind(uuid::Uuid::parse_str(&s.goal)?)
        .bind(uuid::Uuid::parse_str(&series_of(&env, &foreign).await?)?)
        .bind(stranger.into_inner())
        .execute(&admin)
        .await?;
        admin.close().await;
        let goal = read(&env, format!("proxiima://goal/{}", s.goal)).await?;
        assert_links(&goal, &[s.child_link()], &[s.work_link()]);
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("a foreign series stays out of the goal read");
}

/// A bound series whose last live version was forgotten is gone from the read.
#[tokio::test]
async fn a_goal_read_drops_a_bound_series_once_it_is_forgotten() {
    let env = Env::new("proxiima_goal_read_forgotten_work_mcp")
        .await
        .expect("PG required for tests");
    let result: TestResult<()> = async {
        let s = structure(&env).await?;
        bind_work(&env, &s.goal, &s.series).await?;
        env.call("core_forget", serde_json::json!({"memory": s.work}))
            .await?;
        let goal = read(&env, format!("proxiima://goal/{}", s.goal)).await?;
        assert_links(&goal, &[s.child_link()], &[]);
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("a forgotten series leaves the goal read");
}

/// A collaborator who holds a Goal grant and no owner role reads the goal's
/// bound work through that grant, and the children it was not granted stay out.
#[tokio::test]
async fn a_goal_read_names_bound_work_a_goal_grant_reads() {
    let env = Env::new("proxiima_goal_read_granted_work_mcp")
        .await
        .expect("PG required for tests");
    let result: TestResult<()> = async {
        let s = structure(&env).await?;
        bind_work(&env, &s.goal, &s.series).await?;
        let guest = proxiima_core::OwnerId::from(proxiima_core::UserId::new(uuid::Uuid::now_v7()));
        env.call(
            "core_goal",
            serde_json::json!({
                "action": "grant_access", "goal": s.goal,
                "subject": guest.into_inner(), "read_ceiling": "Perspective",
                "write_ceiling": "None", "manage": false,
            }),
        )
        .await?;
        let uri = format!("proxiima://goal/{}", s.goal);
        assert_links(&env.read_as(guest, &uri).await?, &[], &[s.work_link()]);
        let surroundings = env.read_as(guest, &format!("{uri}/surroundings")).await?;
        assert_links(&surroundings, &[], &[s.work_link()]);
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("a Goal grant reads the goal's bound work");
}

/// A bound series is named with its head, so the head moves when the series
/// gets a newer version, and the head is the version the read returns.
#[tokio::test]
async fn a_goal_read_names_the_head_of_each_bound_series() {
    let env = Env::new("proxiima_goal_read_work_head_mcp")
        .await
        .expect("PG required for tests");
    let result: TestResult<()> = async {
        let mut s = structure(&env).await?;
        bind_work(&env, &s.goal, &s.series).await?;
        let newer = env
            .call(
                "core_remember",
                serde_json::json!({
                    "title": "structure work", "body": "a newer version", "tags": [],
                    "supersedes": s.work, "idempotency_key": "work-head",
                }),
            )
            .await?;
        s.work_head = handle_of(&newer)?;
        assert_ne!(s.work_head, s.work);
        let goal = read(&env, format!("proxiima://goal/{}", s.goal)).await?;
        assert_links(&goal, &[s.child_link()], &[s.work_link()]);
        let head = read(&env, format!("proxiima://memory/{}", s.work_head)).await?;
        assert_eq!(head["memory"], serde_json::json!(s.work_head), "{head}");
        assert_eq!(head["series"], serde_json::json!(s.series), "{head}");
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("a goal read names the head of its bound series");
}
