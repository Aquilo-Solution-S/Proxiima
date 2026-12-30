//! `proxiima://goal/{id}/versions`: a series' versions, each with the
//! evidence replayed up to it and the version that declared each handle.

use super::goal_evidence_kinds::{Env, handle_of};
use proxiima::CoreMcpErrorKind;
use proxiima_core::{OwnerId, UserId};
use uuid::Uuid;

type TestResult<T> = Result<T, Box<dyn std::error::Error>>;

/// `(memory, declared_by)` pairs as the resource lists them.
fn declared(pairs: &[(&str, &str)]) -> serde_json::Value {
    serde_json::Value::Array(
        pairs
            .iter()
            .map(|(memory, by)| serde_json::json!({"memory": memory, "declared_by": by}))
            .collect(),
    )
}

/// The `(goal, evidence, evidence_declared)` of each listed version.
fn listed(
    page: &serde_json::Value,
) -> TestResult<Vec<(String, serde_json::Value, serde_json::Value)>> {
    page["versions"]
        .as_array()
        .ok_or("versions")?
        .iter()
        .map(|version| {
            Ok((
                version["goal"].as_str().ok_or("goal")?.to_owned(),
                version["evidence"].clone(),
                version["evidence_declared"].clone(),
            ))
        })
        .collect()
}

async fn step(env: &Env, args: serde_json::Value) -> TestResult<String> {
    handle_of(&env.call("core_goal", args).await?)
}

/// S1 and S3 on the six-version series of storage test R2: set `[a,b]`,
/// start, modify `[c]`, pause, resume, achieve `[a]`.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one series carries S1, S3 and the cursor binding together"
)]
async fn versions_list_each_version_with_its_replayed_and_declaring_evidence() {
    if proxiima_pg_testkit::admin_url_or_skip().is_none() {
        return;
    }
    let env = Env::new("proxiima_goal_versions")
        .await
        .expect("PG required for tests");
    let result: TestResult<()> = async {
        let a = env.remember("versions a").await?;
        let b = env.remember("versions b").await?;
        let c = env.remember("versions c").await?;
        let target = env.interpret("versions motivation", &a).await?;
        let created = env.set_goal(&[&a, &b], &target, "versions-set").await?;
        let set = handle_of(&created)?;
        let series = created["goal_handle"].as_str().ok_or("goal_handle")?.to_owned();
        let started = step(
            &env,
            serde_json::json!({"action": "start", "goal": set, "idempotency_key": "versions-start"}),
        )
        .await?;

        // S1: after start, both handles are listed as the first version's.
        let after_start = env
            .read(&format!("proxiima://goal/{series}/versions"))
            .await?;
        assert_eq!(after_start["handle"], series.as_str());
        let from_set = declared(&[(&a, &set), (&b, &set)]);
        assert_eq!(
            listed(&after_start)?,
            vec![
                (started.clone(), serde_json::json!([a, b]), from_set.clone()),
                (set.clone(), serde_json::json!([a, b]), from_set.clone()),
            ]
        );

        let modified = handle_of(&env.modify_goal(&started, Some(&[&c]), "versions-modify").await?)?;
        let paused = step(
            &env,
            serde_json::json!({
                "action": "pause", "goal": modified, "pending": "keep",
                "reason": "waiting", "idempotency_key": "versions-pause",
            }),
        )
        .await?;
        let resumed = step(
            &env,
            serde_json::json!({"action": "resume", "goal": paused, "idempotency_key": "versions-resume"}),
        )
        .await?;
        let achieved = step(
            &env,
            serde_json::json!({
                "action": "mark_achieved", "goal": resumed, "evidence": [a],
                "idempotency_key": "versions-achieve",
            }),
        )
        .await?;

        // R2's replay, newest first.
        let from_modify = declared(&[(&c, &modified)]);
        let expected = vec![
            (
                achieved.clone(),
                serde_json::json!([c, a]),
                declared(&[(&c, &modified), (&a, &achieved)]),
            ),
            (resumed.clone(), serde_json::json!([c]), from_modify.clone()),
            (paused.clone(), serde_json::json!([c]), from_modify.clone()),
            (modified.clone(), serde_json::json!([c]), from_modify.clone()),
            (started.clone(), serde_json::json!([a, b]), from_set.clone()),
            (set.clone(), serde_json::json!([a, b]), from_set),
        ];

        // S3: pages of two, read by a version id; together they are R2's replay.
        let mut seen = Vec::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0;
        loop {
            let uri = match &cursor {
                None => format!("proxiima://goal/{achieved}/versions?limit=2"),
                Some(cursor) => format!("proxiima://goal/{set}/versions?limit=2&cursor={cursor}"),
            };
            let page = env.read(&uri).await?;
            pages += 1;
            let items = listed(&page)?;
            assert!(items.len() <= 2, "page {pages} holds {}", items.len());
            assert_eq!(items, expected[seen.len()..seen.len() + items.len()].to_vec());
            seen.extend(items);
            assert_eq!(page["has_more"], page["next_cursor"].is_string());
            match page["next_cursor"].as_str() {
                Some(next) => cursor = Some(next.to_owned()),
                None => break,
            }
        }
        assert_eq!(pages, 3);
        assert_eq!(seen, expected);

        // S1: the completion handle names the achieve version.
        let newest = env
            .read(&format!("proxiima://goal/{series}/versions?limit=1"))
            .await?;
        assert_eq!(newest["versions"][0]["state"], "Achieved");
        assert_eq!(
            newest["versions"][0]["evidence_declared"][1],
            serde_json::json!({"memory": a, "declared_by": achieved})
        );

        // A cursor pages only the series it came from.
        let cursor = newest["next_cursor"].as_str().ok_or("next_cursor")?;
        let other = env.set_goal(&[&b], &target, "versions-other").await?;
        let other = handle_of(&other)?;
        let rebound = env
            .read(&format!("proxiima://goal/{other}/versions?cursor={cursor}"))
            .await
            .expect_err("a cursor is bound to its series");
        assert_eq!(rebound.kind(), CoreMcpErrorKind::InvalidInput);
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("Goal versions failed");
}

/// A version id of another owner's Goal that the caller cannot read is
/// refused as an unknown id is: no version is listed and nothing tells the
/// two apart.
#[tokio::test]
async fn versions_of_a_goal_the_caller_cannot_read_are_not_found() {
    if proxiima_pg_testkit::admin_url_or_skip().is_none() {
        return;
    }
    let env = Env::new("proxiima_goal_versions_refused")
        .await
        .expect("PG required for tests");
    let result: TestResult<()> = async {
        let a = env.remember("refused evidence").await?;
        let target = env.interpret("refused motivation", &a).await?;
        let created = env.set_goal(&[&a], &target, "refused-set").await?;
        let version = handle_of(&created)?;
        let series = created["goal_handle"].as_str().ok_or("goal_handle")?;

        let stranger = OwnerId::from(UserId::new(Uuid::now_v7()));
        for id in [version.as_str(), series] {
            let refused = env
                .read_as(stranger, &format!("proxiima://goal/{id}/versions"))
                .await
                .expect_err("another owner's Goal is not listed");
            assert_eq!(refused.kind(), CoreMcpErrorKind::NotFound, "{id}");
            assert!(!refused.to_string().contains(&a), "{refused}");
        }
        let unknown = env
            .read_as(
                stranger,
                &format!("proxiima://goal/{}/versions", Uuid::now_v7()),
            )
            .await
            .expect_err("an unknown Goal is not listed");
        assert_eq!(unknown.kind(), CoreMcpErrorKind::NotFound);

        // The owner reads the same id.
        let own = env
            .read(&format!("proxiima://goal/{version}/versions"))
            .await?;
        assert_eq!(own["versions"][0]["goal"], version.as_str());
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("Goal versions refusal failed");
}

/// An erased series reads as `not_found`, as an unknown id does, for a guest
/// who read its versions before.
#[tokio::test]
async fn versions_of_an_erased_series_are_not_found() {
    if proxiima_pg_testkit::admin_url_or_skip().is_none() {
        return;
    }
    let env = Env::erasable("proxiima_goal_versions_erased")
        .await
        .expect("PG required for tests");
    let result: TestResult<()> = async {
        let a = env.remember("erased evidence").await?;
        let target = env.interpret("erased motivation", &a).await?;
        let created = env.set_goal(&[&a], &target, "erased-set").await?;
        let version = handle_of(&created)?;
        let guest = OwnerId::from(UserId::new(Uuid::now_v7()));
        env.call(
            "core_goal",
            serde_json::json!({
                "action": "grant_access", "goal": created["goal_handle"],
                "subject": guest.into_inner(), "read_ceiling": "Perspective",
                "write_ceiling": "None", "manage": false,
            }),
        )
        .await?;
        let before = env
            .read_as(guest, &format!("proxiima://goal/{version}/versions"))
            .await?;
        assert_eq!(before["versions"][0]["goal"], version.as_str());

        let system = env.system();
        let outcome = env
            .engine()
            .erase_personal_owner(
                &system,
                UserId::new(env.owner.into_inner()),
                "versions-drop".into(),
            )
            .await?;
        assert!(
            matches!(outcome, proxiima::OwnerEraseOutcome::Completed { .. }),
            "{outcome:?}"
        );

        let erased = env
            .read_as(guest, &format!("proxiima://goal/{version}/versions"))
            .await
            .expect_err("an erased series is not listed");
        assert_eq!(erased.kind(), CoreMcpErrorKind::NotFound);
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("erased Goal versions failed");
}

/// An edit names its Goal by the series or by the latest version. By the
/// series it is made from the head, and repeated under its key it answers as
/// it did, whatever happened to the Goal since
/// (`Proxiima.Goals.editedVersion`).
#[tokio::test]
async fn an_edit_takes_the_series_of_a_goal() {
    let env = Env::new("proxiima_goal_edit_by_series")
        .await
        .expect("PG required for tests");
    let result: TestResult<()> = async {
        let fact = env.remember("the shelf is brown").await?;
        let target = env.interpret("the shelf needs paint", &fact).await?;
        let created = env.set_goal(&[&fact], &target, "paint the shelf").await?;
        let (first, series) = (handle_of(&created)?, created["goal_handle"].clone());
        let edits = [
            // Stored without the spaces around it.
            serde_json::json!({"action": "start", "idempotency_key": " start "}),
            serde_json::json!({"action": "modify", "title": "Paint both shelves", "idempotency_key": "same key"}),
            serde_json::json!({"action": "decompose", "idempotency_key": "same key", "children": [
                {"schema_id": "core/simple-text-v1", "title": "Buy paint", "text": "Brown."}
            ]}),
            serde_json::json!({"action": "pause", "pending": "keep", "reason": "No paint.", "idempotency_key": "pause"}),
            serde_json::json!({"action": "resume", "idempotency_key": "resume"}),
        ];
        let written = |answer: &serde_json::Value| {
            let children = answer.get("children").cloned();
            children.map_or(answer["handle"].clone(), |rows| rows[0]["handle"].clone())
        };
        let mut answers = Vec::new();
        for edit in &edits {
            let mut edit = edit.clone();
            edit["goal"] = series.clone();
            let answer = env.call("core_goal", edit.clone()).await?;
            assert_eq!(answer["idempotent_replay"], false, "{answer}");
            answers.push((edit, written(&answer)));
        }
        // One without a key, which changes what the stored modify kept.
        env.call(
            "core_goal",
            serde_json::json!({"action": "modify", "goal": series, "text": "Dark brown."}),
        )
        .await?;
        // By now each was made from an older version than the head.
        for (edit, wrote) in &answers {
            let answer = env.call("core_goal", edit.clone()).await?;
            assert_eq!(answer["idempotent_replay"], true, "{answer}");
            assert_eq!(&written(&answer), wrote, "{edit}");
        }
        let versions = env
            .read(&format!("proxiima://goal/{first}/versions"))
            .await?;
        let said: Vec<_> = versions["versions"]
            .as_array()
            .ok_or("versions")?
            .iter()
            .map(|row| (row["title"].clone(), row["text"].clone()))
            .collect();
        assert_eq!(said[0], ("Paint both shelves".into(), "Dark brown.".into()));
        assert_eq!(said.last().map(|row| &row.0), Some(&"paint the shelf".into()));
        assert_eq!(said.len(), 6, "{versions}");
        // The key stands for the request, not for the Goal.
        let changed = serde_json::json!({
            "action": "modify", "goal": series, "title": "Paint one shelf",
            "idempotency_key": "same key",
        });
        let refused = env.call("core_goal", changed).await.expect_err("changed");
        assert!(refused.to_string().contains("IdempotencyConflict"), "{refused}");
        // An older version stays refused: its reader did not see the head. That
        // comes before anything of its state, which is not the Goal's any more.
        let way_on = format!(
            "not the latest version of its Goal; name the Goal itself, {}",
            series.as_str().ok_or("series")?
        );
        let paused = &answers[3].1;
        for stale in [
            serde_json::json!({"action": "start", "goal": first}),
            serde_json::json!({"action": "start", "goal": paused}),
            serde_json::json!({"action": "mark_achieved", "goal": paused}),
            serde_json::json!({"action": "modify", "goal": paused, "title": "Paint it"}),
        ] {
            let refused = env.call("core_goal", stale.clone()).await.expect_err("stale");
            assert!(refused.to_string().contains(&way_on), "{stale}: {refused}");
        }

        // A forgotten Goal answers what repeats a stored request, no new one.
        for child in [&answers[2].1, &series] {
            let abandon = serde_json::json!({
                "action": "abandon", "goal": child, "idempotency_key": "abandon",
            });
            env.call("core_goal", abandon).await?;
        }
        env.call("core_forget", serde_json::json!({"memory": series}))
            .await?;
        let (start, started) = &answers[0];
        let again = env.call("core_goal", start.clone()).await?;
        assert_eq!(again["idempotent_replay"], true, "{again}");
        assert_eq!(&written(&again), started);
        let fresh = serde_json::json!({"action": "start", "goal": series, "idempotency_key": "new"});
        let refused = env.call("core_goal", fresh).await.expect_err("forgotten");
        assert!(refused.to_string().contains("not found"), "{refused}");
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("Goal edits by series failed");
}

/// A recall names a Goal by an id that a memory read finds nothing under: the
/// read says that it is a Goal and where to read it, to those who may.
#[tokio::test]
async fn a_memory_read_names_the_goal_it_was_asked_for() {
    let env = Env::new("proxiima_goal_by_memory_read")
        .await
        .expect("PG required for tests");
    let result: TestResult<()> = async {
        let fact = env.remember("the shelf is brown").await?;
        let target = env.interpret("the shelf needs paint", &fact).await?;
        let goal = handle_of(&env.set_goal(&[&fact], &target, "repaint the shelf").await?)?;
        // One of this store, as the Goal is.
        let absent = proxiima_core::new_memory_uuid(0).to_string();
        let single = format!("proxiima://memory/{goal}");
        let batch = format!("proxiima://memories?ids={goal},{fact},{absent}");

        let refused = env.read(&single).await.expect_err("a Goal is no memory");
        assert_eq!(refused.kind(), CoreMcpErrorKind::NotFound);
        assert!(
            refused
                .to_string()
                .contains(&format!("proxiima://goal/{goal}")),
            "{refused}"
        );
        let found = env.read(&batch).await?;
        assert_eq!(
            found["goals"],
            serde_json::json!([format!("proxiima://goal/{goal}")]),
            "{found}"
        );
        assert_eq!(found["missing"], serde_json::json!([absent]), "{found}");
        assert_eq!(
            found["memories"].as_array().map(Vec::len),
            Some(1),
            "{found}"
        );

        // Nor is a caller sent to a resource their token does not reach.
        let memories_alone = crate::core_mcp_pg::host_authz(
            &env.owner,
            crate::core_mcp_pg::palette_of(&["resource:memory", "resource:memories"]),
        );
        let refused = env
            .read_as_member(env.owner, &memories_alone, &single)
            .await
            .expect_err("a Goal is no memory");
        let unknown = env
            .read_as_member(
                env.owner,
                &memories_alone,
                &format!("proxiima://memory/{absent}"),
            )
            .await
            .expect_err("absent");
        assert_eq!(
            refused.to_string(),
            unknown.to_string().replace(&absent, &goal)
        );
        let found = env
            .read_as_member(env.owner, &memories_alone, &batch)
            .await?;
        assert_eq!(
            found["missing"],
            serde_json::json!([goal, absent]),
            "{found}"
        );
        assert_eq!(found.get("goals"), None, "{found}");

        // A stranger learns nothing of the Goal.
        let stranger = OwnerId::from(UserId::new(Uuid::now_v7()));
        let refused = env
            .read_as(stranger, &single)
            .await
            .expect_err("not the stranger's");
        assert_eq!(
            refused.to_string(),
            env.read_as(stranger, &format!("proxiima://memory/{absent}"))
                .await
                .expect_err("absent")
                .to_string()
                .replace(&absent, &goal)
        );
        let theirs = env.read_as(stranger, &batch).await?;
        assert_eq!(theirs.get("goals"), None, "{theirs}");
        assert_eq!(
            theirs["missing"],
            serde_json::json!([goal, fact, absent]),
            "{theirs}"
        );
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("a memory read of a Goal");
}
