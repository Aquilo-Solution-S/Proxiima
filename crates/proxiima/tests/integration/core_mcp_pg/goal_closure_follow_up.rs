//! A Goal read says whether its reader may mark that version achieved now,
//! each version says what change wrote it, and a new Goal may follow up an
//! Achieved one (`Proxiima.Goals.completionOffered`,
//! `Proxiima.Goals.changeRecord`, `Proxiima.Goals.followRevision`).

use super::goal_evidence_kinds::Env;
use super::goal_evidence_kinds::handle_of;
use proxiima::CoreMcpError;
use proxiima_core::{AccessCeiling, GoalAccess, OwnerId, Role, UserId};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn series(created: &serde_json::Value) -> TestResult<String> {
    Ok(created["goal_handle"]
        .as_str()
        .ok_or("goal_handle")?
        .to_owned())
}

fn conflicts(result: &Result<serde_json::Value, CoreMcpError>) -> bool {
    matches!(result, Err(err) if err.to_string().contains("IdempotencyConflict"))
}

fn handles(links: &serde_json::Value) -> Vec<String> {
    links
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|link| link["handle"].as_str().map(str::to_owned))
        .collect()
}

fn guest() -> OwnerId {
    OwnerId::from(UserId::new(Uuid::now_v7()))
}

impl Env {
    async fn share_goal(&self, goal_series: &str, guest: OwnerId, works: bool) -> TestResult {
        self.call(
            "core_goal",
            serde_json::json!({
                "action": "grant_access", "goal": goal_series,
                "subject": guest.into_inner(), "read_ceiling": "Perspective",
                "write_ceiling": if works { "Perspective" } else { "None" },
                "works_goals": works, "manage": false,
            }),
        )
        .await?;
        Ok(())
    }

    async fn set_following(
        &self,
        evidence: &str,
        target: &str,
        key: &str,
        follows: Option<&str>,
    ) -> Result<serde_json::Value, CoreMcpError> {
        let mut args = serde_json::json!({
            "action": "set", "schema_id": "core/simple-text-v1",
            "title": key, "text": key, "body": {},
            "evidence": [evidence], "motivated_by": [target],
            "idempotency_key": key,
        });
        if let Some(follows) = follows {
            args["follows"] = serde_json::json!(follows);
        }
        self.call("core_goal", args).await
    }

    async fn close_goal(
        &self,
        action: &str,
        goal: &str,
        note: Option<&str>,
        key: &str,
    ) -> Result<serde_json::Value, CoreMcpError> {
        let mut args = serde_json::json!({
            "action": action, "goal": goal, "idempotency_key": key,
        });
        if let Some(note) = note {
            args["reason"] = serde_json::json!(note);
        }
        self.call("core_goal", args).await
    }

    /// Every version of `goal`'s series, newest first, read two to a page.
    async fn all_versions(&self, goal: &str) -> TestResult<Vec<serde_json::Value>> {
        let mut versions = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let uri = match &cursor {
                None => format!("proxiima://goal/{goal}/versions?limit=2"),
                Some(cursor) => format!("proxiima://goal/{goal}/versions?limit=2&cursor={cursor}"),
            };
            let page = self.read(&uri).await?;
            versions.extend(
                page["versions"]
                    .as_array()
                    .ok_or("versions")?
                    .iter()
                    .cloned(),
            );
            match page["next_cursor"].as_str() {
                Some(next) => cursor = Some(next.to_owned()),
                None => return Ok(versions),
            }
        }
    }
}

fn offered(read: &serde_json::Value) -> TestResult<bool> {
    Ok(read["may_mark_achieved"]
        .as_bool()
        .ok_or("may_mark_achieved")?)
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one closure story keeps each reader's answer beside the write it predicts"
)]
async fn completion_is_offered_to_whom_the_write_admits() {
    if proxiima_pg_testkit::admin_url_or_skip().is_none() {
        return;
    }
    let env = Env::new("proxiima_goal_completion_offered")
        .await
        .expect("PG required for tests");
    let result: TestResult = async {
        let evidence = env.remember("grounds").await?;
        let target = env.interpret("motivation", &evidence).await?;
        let created = env.set_goal(&[&evidence], &target, "closable").await?;
        let (first, goal) = (handle_of(&created)?, series(&created)?);
        let (worker, viewer) = (guest(), guest());
        env.share_goal(&goal, worker, true).await?;
        env.share_goal(&goal, viewer, false).await?;
        let reads_member = guest();
        let reads_authz = env.member(reads_member, Role::viewer().with_goals(GoalAccess::Reads));
        let works_member = guest();
        let works_authz = env.member(
            works_member,
            Role::new(AccessCeiling::Fact, AccessCeiling::Fact)?.with_goals(GoalAccess::Works),
        );
        let uri = format!("proxiima://goal/{goal}");

        // The paged read and the single read answer for their reader.
        let listed = env.read("proxiima://goals?include_text=true").await?;
        let row = listed["goals"]
            .as_array()
            .ok_or("goals")?
            .iter()
            .find(|row| row["handle"] == goal.as_str())
            .ok_or("the goal is listed")?;
        assert!(offered(row)?, "the owner may close its open goal: {row}");
        assert!(offered(&env.read(&uri).await?)?);
        assert!(offered(&env.read_as(worker, &uri).await?)?, "a works grant");
        assert!(!offered(&env.read_as(viewer, &uri).await?)?, "a read grant");
        for (member, authz, what) in [
            (reads_member, &reads_authz, "a member who reads goals"),
            (works_member, &works_authz, "a member who works goals"),
        ] {
            assert!(
                !offered(&env.read_as_member(member, authz, &uri).await?)?,
                "{what} administers nothing and holds no grant"
            );
        }
        env.call_as_member(
            works_member,
            &works_authz,
            "core_goal",
            serde_json::json!({
                "action": "mark_achieved", "goal": first, "evidence": [],
                "idempotency_key": "member-achieves",
            }),
        )
        .await
        .expect_err("the write refuses whom the read did not offer");

        // An open child the worker cannot read closes the offer, without a trace.
        let split = env
            .decompose_goal(&first, &[&[&evidence]], &target, "split")
            .await?;
        let child = handle_of(split["children"].get(0).ok_or("child")?)?;
        let child_series =
            series(split["children"].get(0).ok_or("child")?).unwrap_or_else(|_| child.clone());
        let owned = env.read(&uri).await?;
        assert!(!offered(&owned)?, "an open child: {owned}");
        let seen = env.read_as(worker, &uri).await?;
        assert!(!offered(&seen)?, "a hidden open child");
        assert!(handles(&seen["children"]).is_empty(), "{seen}");
        let text = seen.to_string();
        assert!(!text.contains(child.as_str()) && !text.contains(child_series.as_str()));
        let listed = env
            .read_as(worker, "proxiima://goals?include_text=true")
            .await?;
        assert!(!listed.to_string().contains(child.as_str()), "{listed}");

        // A paused child is still open; an abandoned one is closed.
        let paused = env
            .call(
                "core_goal",
                serde_json::json!({
                    "action": "pause", "goal": child, "pending": "keep",
                    "reason": "waiting", "idempotency_key": "child-pause",
                }),
            )
            .await?;
        assert!(!offered(&env.read(&uri).await?)?, "a paused child");
        assert!(!offered(&env.read_as(worker, &uri).await?)?);
        env.close_goal("abandon", &handle_of(&paused)?, None, "child-abandon")
            .await?;
        let head = env.read(&uri).await?;
        assert!(offered(&head)?, "every child closed: {head}");
        assert!(offered(&env.read_as(worker, &uri).await?)?);
        assert!(!offered(&env.read_as(viewer, &uri).await?)?);

        // Only the head is offered, and a paused head is not.
        let modified = env
            .modify_goal(head["goal"].as_str().ok_or("goal")?, None, "edit")
            .await?;
        let modified = handle_of(&modified)?;
        // Each version read as at that version: only the head is offered.
        let versions = env.all_versions(&goal).await?;
        assert!(versions.len() > 1, "an older version is read too");
        assert!(
            versions
                .iter()
                .all(|v| offered(v).ok() == Some(v["goal"] == modified.as_str())),
            "{versions:?}"
        );
        let paused = env
            .call(
                "core_goal",
                serde_json::json!({
                    "action": "pause", "goal": modified, "pending": "keep",
                    "reason": "held", "idempotency_key": "pause",
                }),
            )
            .await?;
        assert!(!offered(&env.read(&uri).await?)?, "a paused head");
        let resumed = env
            .call(
                "core_goal",
                serde_json::json!({
                    "action": "resume", "goal": handle_of(&paused)?, "idempotency_key": "resume",
                }),
            )
            .await?;

        // The worker closes what it was offered; nobody is offered it again.
        let achieved = env
            .call_as(
                worker,
                "core_goal",
                serde_json::json!({
                    "action": "mark_achieved", "goal": handle_of(&resumed)?,
                    "evidence": [], "reason": "done", "idempotency_key": "worker-achieves",
                }),
            )
            .await?;
        let closed = env
            .read(&format!("proxiima://goal/{}", handle_of(&achieved)?))
            .await?;
        assert_eq!(closed["state"], "Achieved");
        assert!(!offered(&closed)?);
        assert!(!offered(&env.read_as(worker, &uri).await?)?);
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("completion is offered to whom the write admits");
}

#[tokio::test]
async fn each_version_reads_the_change_that_wrote_it() {
    if proxiima_pg_testkit::admin_url_or_skip().is_none() {
        return;
    }
    let env = Env::new("proxiima_goal_change_record")
        .await
        .expect("PG required for tests");
    let result: TestResult = async {
        let evidence = env.remember("grounds").await?;
        let target = env.interpret("motivation", &evidence).await?;
        let created = env.set_goal(&[&evidence], &target, "recorded").await?;
        let goal = series(&created)?;
        let paused = env
            .call(
                "core_goal",
                serde_json::json!({
                    "action": "pause", "goal": handle_of(&created)?, "pending": "keep",
                    "reason": "waiting on review", "idempotency_key": "pause",
                }),
            )
            .await?;
        let resumed = env
            .call(
                "core_goal",
                serde_json::json!({
                    "action": "resume", "goal": handle_of(&paused)?, "idempotency_key": "resume",
                }),
            )
            .await?;
        let resumed = handle_of(&resumed)?;
        let abandoned = env
            .close_goal("abandon", &resumed, Some("  a better plan  "), "abandon")
            .await?;

        // A lost reply replays once; a changed note under the key conflicts.
        let retried = env
            .close_goal("abandon", &resumed, Some("  a better plan  "), "abandon")
            .await?;
        assert_eq!(handle_of(&retried)?, handle_of(&abandoned)?);
        let renoted = env
            .close_goal("abandon", &resumed, Some("another reason"), "abandon")
            .await;
        assert!(conflicts(&renoted), "{renoted:?}");
        let unnoted = env.close_goal("abandon", &resumed, None, "abandon").await;
        assert!(conflicts(&unnoted), "{unnoted:?}");

        // Each version, page by page, says what wrote it; no note is evidence.
        let versions = env.all_versions(&goal).await?;
        let changes: Vec<&serde_json::Value> = versions.iter().map(|v| &v["change"]).collect();
        assert_eq!(
            changes,
            [
                &serde_json::json!({"kind": "abandon", "note": "a better plan"}),
                &serde_json::json!({"kind": "resume"}),
                &serde_json::json!({"kind": "pause", "pending": "keep", "reason": "waiting on review"}),
                &serde_json::json!({"kind": "set"}),
            ]
        );
        for version in &versions {
            assert_eq!(version["evidence"], serde_json::json!([evidence]), "{version}");
        }

        // An achieve carries its note; a bad note writes nothing.
        let other = env.set_goal(&[&evidence], &target, "achieved").await?;
        let other_goal = handle_of(&other)?;
        for (note, what) in [("   ", "a blank note"), (&*"n".repeat(1001), "an oversized note")] {
            let refused = env
                .close_goal("mark_achieved", &other_goal, Some(note), "bad-note")
                .await;
            assert!(refused.is_err(), "{what}: {refused:?}");
        }
        assert_eq!(env.all_versions(&other_goal).await?.len(), 1, "nothing written");
        let achieved = env
            .close_goal("mark_achieved", &other_goal, Some("shipped"), "achieve")
            .await?;
        let read = env.read(&format!("proxiima://goal/{}", handle_of(&achieved)?)).await?;
        assert_eq!(read["change"], serde_json::json!({"kind": "achieve", "note": "shipped"}));
        assert_eq!(read["evidence"], serde_json::json!([evidence]));

        // The history above needed no change record: this host keeps none.
        let admin = env.admin().await?;
        let records: i64 = sqlx::query_scalar("SELECT count(*) FROM proxiima_core.goal_change_v1")
            .fetch_one(&admin)
            .await?;
        admin.close().await;
        assert_eq!(records, 0);
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("each version reads the change that wrote it");
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one follow-up story keeps both ends and each audience together"
)]
async fn a_follow_up_names_an_achieved_goal_both_ways() {
    if proxiima_pg_testkit::admin_url_or_skip().is_none() {
        return;
    }
    let env = Env::new("proxiima_goal_follow_up")
        .await
        .expect("PG required for tests");
    let result: TestResult = async {
        let evidence = env.remember("grounds").await?;
        let target = env.interpret("motivation", &evidence).await?;
        let done = env.set_goal(&[&evidence], &target, "done").await?;
        let done_series = series(&done)?;
        let open = env.set_goal(&[&evidence], &target, "open").await?;

        // Only an Achieved series of this space can be followed up.
        for (follows, what) in [
            (series(&open)?, "an Active goal"),
            (Uuid::now_v7().to_string(), "an unknown series"),
        ] {
            let refused = env
                .set_following(&evidence, &target, "refused", Some(&follows))
                .await
                .expect_err(what);
            assert!(
                refused
                    .to_string()
                    .contains("follows must name an Achieved goal"),
                "{what}: {refused}"
            );
            assert!(
                !refused.to_string().contains(follows.as_str()),
                "{what}: {refused}"
            );
        }
        env.set_following(&evidence, &target, "malformed", Some("not-a-goal"))
            .await
            .expect_err("a malformed follows");
        env.close_goal("mark_achieved", &handle_of(&done)?, None, "achieve")
            .await?;
        let follow_up = env
            .set_following(&evidence, &target, "follow-up", Some(&done_series))
            .await?;
        let follow_series = series(&follow_up)?;

        // A retry replays; a changed follows under the key conflicts.
        let retried = env
            .set_following(&evidence, &target, "follow-up", Some(&done_series))
            .await?;
        assert_eq!(handle_of(&retried)?, handle_of(&follow_up)?);
        let unfollowed = env
            .set_following(&evidence, &target, "follow-up", None)
            .await;
        assert!(conflicts(&unfollowed), "{unfollowed:?}");

        // Both ends read it, and every later version keeps it.
        env.modify_goal(&handle_of(&follow_up)?, None, "follow-up-edit")
            .await?;
        for version in env.all_versions(&follow_series).await? {
            assert_eq!(version["follows"], done_series.as_str(), "{version}");
        }
        let followed = env.read(&format!("proxiima://goal/{done_series}")).await?;
        assert_eq!(
            handles(&followed["follow_ups"]),
            std::slice::from_ref(&follow_series)
        );
        assert_eq!(
            followed["state"], "Achieved",
            "following grants and reopens nothing"
        );
        assert!(handles(&followed["children"]).is_empty());
        assert!(handles(&followed["dependents"]).is_empty());
        let unrelated = env
            .read(&format!("proxiima://goal/{}", series(&open)?))
            .await?;
        assert!(unrelated["follows"].is_null());
        assert!(handles(&unrelated["follow_ups"]).is_empty());

        // A guest reads each end only as far as it reads the other.
        let reader = guest();
        env.share_goal(&follow_series, reader, false).await?;
        let follow_uri = format!("proxiima://goal/{follow_series}");
        let done_uri = format!("proxiima://goal/{done_series}");
        let seen = env.read_as(reader, &follow_uri).await?;
        assert!(seen["follows"].is_null(), "{seen}");
        assert!(!seen.to_string().contains(done_series.as_str()));
        assert!(env.read_as(reader, &done_uri).await.is_err());
        env.share_goal(&done_series, reader, false).await?;
        assert_eq!(
            env.read_as(reader, &follow_uri).await?["follows"],
            done_series.as_str()
        );
        assert_eq!(
            handles(&env.read_as(reader, &done_uri).await?["follow_ups"]),
            std::slice::from_ref(&follow_series)
        );
        env.call(
            "core_goal",
            serde_json::json!({
                "action": "revoke_access", "goal": follow_series,
                "subject": reader.into_inner(),
            }),
        )
        .await?;
        let revoked = env.read_as(reader, &done_uri).await?;
        assert!(handles(&revoked["follow_ups"]).is_empty(), "{revoked}");
        assert!(!revoked.to_string().contains(follow_series.as_str()));
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("a follow-up names an Achieved goal both ways");
}
