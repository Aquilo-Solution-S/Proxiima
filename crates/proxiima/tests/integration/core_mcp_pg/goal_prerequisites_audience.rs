//! A Goal audience member reads a shared Goal's prerequisites and dependents
//! only as far as it reads those Goals, and edits it without changing what
//! it waits on (`Proxiima.Goals.prerequisiteReadiness`).

use super::goal_evidence_kinds::Env;
use super::goal_evidence_kinds::handle_of;
use proxiima_core::{GoalAccess, GroupId, OwnerId, Role, UserId};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn series(created: &serde_json::Value) -> TestResult<String> {
    Ok(created["goal_handle"]
        .as_str()
        .ok_or("goal_handle")?
        .to_owned())
}

impl Env {
    async fn set_waiting(
        &self,
        evidence: &str,
        target: &str,
        key: &str,
        prerequisites: &[&str],
    ) -> TestResult<serde_json::Value> {
        Ok(self
            .call(
                "core_goal",
                serde_json::json!({
                    "action": "set", "schema_id": "core/simple-text-v1",
                    "title": key, "text": key, "body": {},
                    "evidence": [evidence], "motivated_by": [target],
                    "prerequisites": prerequisites, "idempotency_key": key,
                }),
            )
            .await?)
    }

    async fn grant(&self, created: &serde_json::Value, guest: OwnerId, works: bool) -> TestResult {
        self.call(
            "core_goal",
            serde_json::json!({
                "action": "grant_access", "goal_handle": created["goal_handle"],
                "subject": guest.into_inner(), "read_ceiling": "Perspective",
                "write_ceiling": if works { "Perspective" } else { "None" },
                "works_goals": works, "manage": false,
            }),
        )
        .await?;
        Ok(())
    }
}

fn handles(links: &serde_json::Value) -> Vec<String> {
    links
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|link| link["handle"].as_str().map(str::to_owned))
        .collect()
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one audience scenario keeps the reads, the edit and the start together"
)]
async fn an_audience_reads_no_prerequisite_or_dependent_it_cannot_read() {
    if proxiima_pg_testkit::admin_url_or_skip().is_none() {
        return;
    }
    let env = Env::new("proxiima_goal_prerequisite_audience")
        .await
        .expect("PG required for tests");
    let result: TestResult = async {
        let evidence = handle_of(
            &env.call(
                "core_remember",
                serde_json::json!({"title": "grounds", "body": "grounds", "tags": []}),
            )
            .await?,
        )?;
        let target = env.interpret("motivation", &evidence).await?;
        let hidden = env.set_waiting(&evidence, &target, "hidden", &[]).await?;
        let visible = env.set_waiting(&evidence, &target, "visible", &[]).await?;
        let (hidden_series, visible_series) = (series(&hidden)?, series(&visible)?);
        let shared = env
            .set_waiting(
                &evidence,
                &target,
                "shared",
                &[&hidden_series, &visible_series],
            )
            .await?;
        let shared_series = series(&shared)?;
        let watched = env
            .set_waiting(&evidence, &target, "watched", &[&shared_series])
            .await?;
        let unseen = env
            .set_waiting(&evidence, &target, "unseen", &[&shared_series])
            .await?;
        let guest = OwnerId::from(UserId::new(Uuid::now_v7()));
        env.grant(&shared, guest, true).await?;
        env.grant(&visible, guest, false).await?;
        env.grant(&watched, guest, false).await?;
        let goal = handle_of(&shared)?;

        // The owner reads both prerequisites and both dependents.
        let owned = env.read(&format!("proxiima://goal/{goal}")).await?;
        assert_eq!(
            owned["prerequisites"],
            serde_json::json!([hidden_series, visible_series])
        );
        assert_eq!(owned["readiness"], "Waiting");
        let mut dependents = handles(&owned["dependents"]);
        dependents.sort_unstable();
        let mut expected = vec![series(&watched)?, series(&unseen)?];
        expected.sort_unstable();
        assert_eq!(dependents, expected);

        // The guest reads only what it reads, blocked by what it cannot.
        let hidden_ids = [
            hidden_series.clone(),
            handle_of(&hidden)?,
            series(&unseen)?,
            handle_of(&unseen)?,
        ];
        for uri in [
            format!("proxiima://goal/{goal}"),
            format!("proxiima://goal/{goal}/surroundings"),
        ] {
            let read = env.read_as(guest, &uri).await?;
            assert_eq!(
                read["prerequisites"],
                serde_json::json!([visible_series]),
                "{uri}"
            );
            assert_eq!(read["readiness"], "Blocked", "{uri}");
            assert_eq!(handles(&read["dependents"]), [series(&watched)?], "{uri}");
            let text = read.to_string();
            for id in &hidden_ids {
                assert!(!text.contains(id.as_str()), "{uri} names {id}");
            }
        }
        let watched_read = env
            .read_as(guest, &format!("proxiima://goal/{}", handle_of(&watched)?))
            .await?;
        assert_eq!(
            watched_read["prerequisites"],
            serde_json::json!([shared_series])
        );
        assert!(
            env.read_as(guest, &format!("proxiima://goal/{}", handle_of(&hidden)?))
                .await
                .is_err(),
            "the hidden prerequisite stays unreadable"
        );

        // The guest's edit keeps what the Goal waits on and cannot change it.
        let declared = env
            .call_as(
                guest,
                "core_goal",
                serde_json::json!({
                    "action": "modify", "goal": goal, "schema_id": "core/simple-text-v1",
                    "title": "guest", "text": "guest", "body": {},
                    "prerequisites": [visible_series],
                    "idempotency_key": "guest-declares",
                }),
            )
            .await
            .expect_err("an audience declares no prerequisites");
        assert!(
            declared
                .to_string()
                .contains("changing Goal prerequisites requires owner authority"),
            "{declared}"
        );
        let edited = env
            .call_as(
                guest,
                "core_goal",
                serde_json::json!({
                    "action": "modify", "goal": goal, "schema_id": "core/simple-text-v1",
                    "title": "guest", "text": "guest", "body": {},
                    "idempotency_key": "guest-edits",
                }),
            )
            .await?;
        let edited = handle_of(&edited)?;
        let owned = env.read(&format!("proxiima://goal/{edited}")).await?;
        assert_eq!(
            owned["prerequisites"],
            serde_json::json!([hidden_series, visible_series]),
            "the guest's edit carries the hidden prerequisite"
        );

        // Both prerequisites achieved: the guest, who cannot read one, is
        // still refused; the owner starts it.
        for (created, key) in [(&hidden, "hidden-done"), (&visible, "visible-done")] {
            env.call(
                "core_goal",
                serde_json::json!({
                    "action": "mark_achieved", "goal": handle_of(created)?,
                    "evidence": [evidence], "idempotency_key": key,
                }),
            )
            .await?;
        }
        let refused = env
            .call_as(
                guest,
                "core_goal",
                serde_json::json!({
                    "action": "start", "goal": edited, "idempotency_key": "guest-start",
                }),
            )
            .await
            .expect_err("an unreadable prerequisite keeps the guest's start refused");
        assert!(
            refused
                .to_string()
                .contains("goal prerequisites are not achieved: Blocked"),
            "{refused}"
        );
        assert!(!refused.to_string().contains(hidden_series.as_str()));
        env.call(
            "core_goal",
            serde_json::json!({
                "action": "start", "goal": edited, "idempotency_key": "owner-start",
            }),
        )
        .await?;
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("an audience reads no prerequisite it cannot read");
}

/// A Group member whose role reads the Group's Goals and works none works
/// three through direct grants. While the membership holds, its start reads
/// a prerequisite no grant shows through that role. Once the membership is
/// revoked, its authority sealed at authentication still claims the role,
/// but the start reads the membership the write holds again: the same
/// prerequisite is unreadable and the start stays Blocked. A prerequisite a
/// direct grant reads still admits its start, and the owner starts the
/// refused one.
#[tokio::test]
async fn a_revoked_membership_reads_no_prerequisite_at_start() {
    if proxiima_pg_testkit::admin_url_or_skip().is_none() {
        return;
    }
    let subject = OwnerId::from(UserId::new(Uuid::now_v7()));
    let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
    let env = Env::in_owner("proxiima_goal_prerequisite_revoked", group, subject)
        .await
        .expect("PG required for tests");
    let result: TestResult = async {
        let evidence = handle_of(
            &env.call(
                "core_remember",
                serde_json::json!({"title": "grounds", "body": "grounds", "tags": []}),
            )
            .await?,
        )?;
        let target = env.interpret("motivation", &evidence).await?;
        let hidden = env.set_waiting(&evidence, &target, "hidden", &[]).await?;
        let visible = env.set_waiting(&evidence, &target, "visible", &[]).await?;
        let (hidden_series, visible_series) = (series(&hidden)?, series(&visible)?);
        let before = env
            .set_waiting(&evidence, &target, "before", &[&hidden_series])
            .await?;
        let after = env
            .set_waiting(&evidence, &target, "after", &[&hidden_series])
            .await?;
        let direct = env
            .set_waiting(&evidence, &target, "direct", &[&visible_series])
            .await?;
        let member = OwnerId::from(UserId::new(Uuid::now_v7()));
        let member_authz = env
            .stored_member(member, Role::viewer().with_goals(GoalAccess::Reads))
            .await?;
        for created in [&before, &after, &direct] {
            env.grant(created, member, true).await?;
        }
        env.grant(&visible, member, false).await?;
        for (created, key) in [(&hidden, "hidden-done"), (&visible, "visible-done")] {
            env.call(
                "core_goal",
                serde_json::json!({
                    "action": "mark_achieved", "goal": handle_of(created)?,
                    "evidence": [evidence], "idempotency_key": key,
                }),
            )
            .await?;
        }
        let start = |created: &serde_json::Value, key: &str| -> TestResult<serde_json::Value> {
            Ok(serde_json::json!({
                "action": "start", "goal": handle_of(created)?, "idempotency_key": key,
            }))
        };

        // The membership holds: the role reads the hidden prerequisite.
        let read = env
            .read_as_member(
                member,
                &member_authz,
                &format!("proxiima://goal/{}", handle_of(&before)?),
            )
            .await?;
        assert_eq!(read["prerequisites"], serde_json::json!([hidden_series]));
        assert_eq!(read["readiness"], "Ready");
        env.call_as_member(
            member,
            &member_authz,
            "core_goal",
            start(&before, "before")?,
        )
        .await?;

        // Revoked: the sealed authority still claims the role.
        env.revoke(&member_authz).await?;
        let refused = env
            .call_as_member(member, &member_authz, "core_goal", start(&after, "after")?)
            .await
            .expect_err("a revoked membership reads no prerequisite at start");
        assert!(
            refused
                .to_string()
                .contains("goal prerequisites are not achieved: Blocked"),
            "{refused}"
        );
        assert!(!refused.to_string().contains(hidden_series.as_str()));
        env.call_as_member(
            member,
            &member_authz,
            "core_goal",
            start(&direct, "direct")?,
        )
        .await?;
        env.call("core_goal", start(&after, "owner-after")?).await?;
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("a revoked membership reads no prerequisite at start");
}

/// What a refused write must leave as it was: the dependent's head and its
/// versions, and the owner's Goal rows and replay keys.
async fn written(
    admin: &sqlx::PgPool,
    owner: OwnerId,
    series: &str,
) -> TestResult<(Uuid, i64, i64, i64)> {
    Ok(sqlx::query_as(
        "SELECT (SELECT t FROM proxiima_core.goal_head WHERE handle = $2::uuid),
                (SELECT count(*) FROM proxiima_core.goal WHERE handle = $2::uuid),
                (SELECT count(*) FROM proxiima_core.goal WHERE owner_id = $1),
                (SELECT count(*) FROM proxiima_core.goal_replay_declaration WHERE owner_id = $1)",
    )
    .bind(owner.into_inner())
    .bind(series)
    .fetch_one(admin)
    .await?)
}

/// Wait until a session waits on a lock `holder` holds, and answer the
/// statement it waits in. A barrier, not a timer: it returns once the wait
/// is visible, and the deadline only fails a write that never reaches it.
pub(super) async fn waiting_on(admin: &sqlx::PgPool, holder: i32) -> TestResult<String> {
    Ok(
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                let waiting: Option<String> = sqlx::query_scalar(
                    "SELECT query FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))",
                )
                .bind(holder)
                .fetch_optional(admin)
                .await?;
                if let Some(query) = waiting {
                    return Ok::<_, sqlx::Error>(query);
                }
                tokio::task::yield_now().await;
            }
        })
        .await??,
    )
}

/// A guest's only read of an Achieved prerequisite is a Goal grant that
/// lapses after the start's guard read it and before the start's final
/// check: the start is refused and leaves nothing. A barrier holds the start
/// at its replay key, after the guard and before the final check, while the
/// grant lapses (its expiry set behind the clock). Renewed, the same request
/// starts the Goal once and then replays.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "the barrier, the lapse, the refusal and the renewal are one ordering"
)]
async fn a_read_grant_that_lapses_before_the_final_check_refuses_the_start() {
    if proxiima_pg_testkit::admin_url_or_skip().is_none() {
        return;
    }
    let env = Env::new("proxiima_goal_prerequisite_lapsed")
        .await
        .expect("PG required for tests");
    let result: TestResult = async {
        let evidence = handle_of(
            &env.call(
                "core_remember",
                serde_json::json!({"title": "grounds", "body": "grounds", "tags": []}),
            )
            .await?,
        )?;
        let target = env.interpret("motivation", &evidence).await?;
        let prerequisite = env.set_waiting(&evidence, &target, "lapsing", &[]).await?;
        let prerequisite_series = series(&prerequisite)?;
        let dependent = env
            .set_waiting(&evidence, &target, "dependent", &[&prerequisite_series])
            .await?;
        let dependent_series = series(&dependent)?;
        env.call(
            "core_goal",
            serde_json::json!({
                "action": "mark_achieved", "goal": handle_of(&prerequisite)?,
                "evidence": [evidence], "idempotency_key": "lapsing-done",
            }),
        )
        .await?;
        let guest = OwnerId::from(UserId::new(Uuid::now_v7()));
        env.grant(&dependent, guest, true).await?;
        env.grant(&prerequisite, guest, false).await?;
        let read = env
            .read_as(
                guest,
                &format!("proxiima://goal/{}", handle_of(&dependent)?),
            )
            .await?;
        assert_eq!(read["readiness"], "Ready");
        let admin = env.admin().await?;
        let before = written(&admin, env.owner, &dependent_series).await?;
        let start = serde_json::json!({
            "action": "start", "goal": handle_of(&dependent)?, "idempotency_key": "guest-start",
        });

        // The barrier: an uncommitted row under the start's replay key.
        let mut barrier = admin.begin().await?;
        let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *barrier)
            .await?;
        sqlx::query(
            "INSERT INTO proxiima_core.goal_replay_declaration
                 (owner_id, edit_request, request_id, prior_goal_t, prior_handle,
                  goal_t, declaration, edge_count)
             VALUES ($1, true, 'guest-start', $2::uuid, $3::uuid, $2::uuid, '{}', 0)",
        )
        .bind(env.owner.into_inner())
        .bind(handle_of(&dependent)?)
        .bind(&dependent_series)
        .execute(&mut *barrier)
        .await?;
        let held_start = env.call_as(guest, "core_goal", start.clone());
        tokio::pin!(held_start);
        let held = tokio::select! {
            biased;
            done = &mut held_start => panic!("the start finished before its replay key: {done:?}"),
            held = waiting_on(&admin, holder) => held?,
        };
        assert!(
            held.contains("goal_replay_declaration"),
            "the start waits at its replay key, past its guard: {held}"
        );
        // The guest's only read of the prerequisite lapses.
        sqlx::query(
            "UPDATE proxiima_core.goal_access_grant
                SET expires_at = statement_timestamp() - interval '1 second'
              WHERE goal_handle = $1::uuid AND subject_id = $2",
        )
        .bind(&prerequisite_series)
        .bind(guest.into_inner())
        .execute(&admin)
        .await?;
        barrier.rollback().await?;
        let refused = held_start
            .await
            .expect_err("a lapsed read of a prerequisite refuses the start");
        assert!(
            refused
                .to_string()
                .contains("goal prerequisites are not achieved: Blocked"),
            "{refused}"
        );
        assert!(!refused.to_string().contains(prerequisite_series.as_str()));
        assert_eq!(
            written(&admin, env.owner, &dependent_series).await?,
            before,
            "the refused start leaves the head, its versions and the replay keys"
        );

        // Renewed: the same request starts the Goal once, then replays.
        sqlx::query(
            "UPDATE proxiima_core.goal_access_grant SET expires_at = NULL
              WHERE goal_handle = $1::uuid AND subject_id = $2",
        )
        .bind(&prerequisite_series)
        .bind(guest.into_inner())
        .execute(&admin)
        .await?;
        let started = env.call_as(guest, "core_goal", start.clone()).await?;
        assert_eq!(started["idempotent_replay"], false, "{started}");
        let replayed = env.call_as(guest, "core_goal", start).await?;
        assert_eq!(replayed["idempotent_replay"], true, "{replayed}");
        assert_eq!(replayed["handle"], started["handle"]);
        let (head_t, versions, goals, keys) = written(&admin, env.owner, &dependent_series).await?;
        assert_eq!(
            (versions, goals, keys),
            (before.1 + 1, before.2 + 1, before.3 + 1),
            "one start written"
        );
        assert_eq!(
            head_t.to_string(),
            started["handle"].as_str().ok_or("handle")?
        );
        admin.close().await;
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("a lapsed prerequisite read refuses the start");
}

/// A Group administrator through stored membership, who also works the
/// dependent Goal through a direct grant, starts it while the membership
/// holds. Once the membership is revoked, its authority sealed at
/// authentication still claims Admin, but a start on that role reads the
/// stored membership again before it reads a prerequisite
/// (`Proxiima.OwnerAuthority.recheckedAtCommit`): the start is refused
/// without a word about the prerequisite, nothing is written, and the owner
/// starts the same Goal.
#[tokio::test]
async fn a_revoked_administrator_reads_no_prerequisite_at_start() {
    if proxiima_pg_testkit::admin_url_or_skip().is_none() {
        return;
    }
    let subject = OwnerId::from(UserId::new(Uuid::now_v7()));
    let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
    let env = Env::in_owner("proxiima_goal_prerequisite_revoked_admin", group, subject)
        .await
        .expect("PG required for tests");
    let result: TestResult = async {
        let evidence = handle_of(
            &env.call(
                "core_remember",
                serde_json::json!({"title": "grounds", "body": "grounds", "tags": []}),
            )
            .await?,
        )?;
        let target = env.interpret("motivation", &evidence).await?;
        let hidden = env.set_waiting(&evidence, &target, "hidden", &[]).await?;
        let hidden_series = series(&hidden)?;
        let before = env
            .set_waiting(&evidence, &target, "before", &[&hidden_series])
            .await?;
        let after = env
            .set_waiting(&evidence, &target, "after", &[&hidden_series])
            .await?;
        env.call(
            "core_goal",
            serde_json::json!({
                "action": "mark_achieved", "goal": handle_of(&hidden)?,
                "evidence": [evidence], "idempotency_key": "hidden-done",
            }),
        )
        .await?;
        let admin = OwnerId::from(UserId::new(Uuid::now_v7()));
        let admin_authz = env.stored_member(admin, Role::admin()).await?;
        env.grant(&after, admin, true).await?;
        let start = |created: &serde_json::Value, key: &str| -> TestResult<serde_json::Value> {
            Ok(serde_json::json!({
                "action": "start", "goal": handle_of(created)?, "idempotency_key": key,
            }))
        };
        env.call_as_member(admin, &admin_authz, "core_goal", start(&before, "before")?)
            .await?;

        env.revoke(&admin_authz).await?;
        let goal = format!("proxiima://goal/{}", handle_of(&after)?);
        let unstarted = env.read(&goal).await?;
        let refused = env
            .call_as_member(admin, &admin_authz, "core_goal", start(&after, "after")?)
            .await
            .expect_err("a revoked administrator reads no prerequisite at start");
        assert!(
            refused
                .to_string()
                .contains("the caller's current role on the owner does not admit this write"),
            "{refused}"
        );
        assert!(!refused.to_string().contains(hidden_series.as_str()));
        assert_eq!(env.read(&goal).await?, unstarted, "nothing is written");
        env.call("core_goal", start(&after, "owner-after")?).await?;
        assert_eq!(env.read(&goal).await?["state"], "InProgress");
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("a revoked administrator reads no prerequisite at start");
}

/// A Group administrator through stored membership names the owner's Goals
/// as prerequisites and follow-ups in a set, a modify and a decomposition
/// while the membership holds. Once it is revoked, its authority sealed at
/// authentication still claims Admin, but each write reads the stored
/// membership again under the owner fence before it reads a Goal it names
/// (`Proxiima.OwnerAuthority.recheckedAtCommit`): each is refused without a
/// word about what it names, no Goal row is written, and the owner declares
/// the same.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one revocation scenario keeps the control, the refusals and the owner's write together"
)]
async fn a_revoked_administrator_declares_no_relation() {
    if proxiima_pg_testkit::admin_url_or_skip().is_none() {
        return;
    }
    let subject = OwnerId::from(UserId::new(Uuid::now_v7()));
    let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
    let env = Env::in_owner("proxiima_goal_relation_revoked_admin", group, subject)
        .await
        .expect("PG required for tests");
    let result: TestResult = async {
        let evidence = handle_of(
            &env.call(
                "core_remember",
                serde_json::json!({"title": "grounds", "body": "grounds", "tags": []}),
            )
            .await?,
        )?;
        let target = env.interpret("motivation", &evidence).await?;
        let hidden = series(&env.set_waiting(&evidence, &target, "hidden", &[]).await?)?;
        let done = env.set_waiting(&evidence, &target, "done", &[]).await?;
        env.call(
            "core_goal",
            serde_json::json!({
                "action": "mark_achieved", "goal": handle_of(&done)?,
                "evidence": [evidence], "idempotency_key": "done-done",
            }),
        )
        .await?;
        let done = series(&done)?;
        let parent = handle_of(&env.set_waiting(&evidence, &target, "parent", &[]).await?)?;
        let edited = handle_of(&env.set_waiting(&evidence, &target, "edited", &[]).await?)?;
        let set = |key: &str, follows: Option<&str>| {
            let mut args = serde_json::json!({
                "action": "set", "schema_id": "core/simple-text-v1",
                "title": key, "text": key, "body": {},
                "evidence": [evidence], "motivated_by": [target],
                "idempotency_key": key,
            });
            match follows {
                Some(follows) => args["follows"] = serde_json::json!(follows),
                None => args["prerequisites"] = serde_json::json!([hidden]),
            }
            args
        };
        let modify = |goal: &str, key: &str| {
            serde_json::json!({
                "action": "modify", "goal": goal, "schema_id": "core/simple-text-v1",
                "title": key, "text": key, "body": {},
                "prerequisites": [hidden], "idempotency_key": key,
            })
        };
        let decompose = |key: &str| {
            serde_json::json!({
                "action": "decompose", "parent_goal": parent,
                "children": [{
                    "schema_id": "core/simple-text-v1", "title": key, "text": key, "body": {},
                    "prerequisites": [hidden],
                }],
                "idempotency_key": key,
            })
        };
        let admin = OwnerId::from(UserId::new(Uuid::now_v7()));
        let admin_authz = env.stored_member(admin, Role::admin()).await?;
        // Each write is called in the Group's space, where the Goals it names live.
        for args in [
            set("set-held", None),
            set("follow-held", Some(&done)),
            decompose("decompose-held"),
        ] {
            env.call_as_member(group, &admin_authz, "core_goal", args)
                .await?;
        }
        let edited = handle_of(
            &env.call_as_member(
                group,
                &admin_authz,
                "core_goal",
                modify(&edited, "modify-held"),
            )
            .await?,
        )?;

        env.revoke(&admin_authz).await?;
        let rows = env.goal_rows().await?;
        for (write, args) in [
            ("set", set("set-revoked", None)),
            ("follow-up", set("follow-revoked", Some(&done))),
            ("modify", modify(&edited, "modify-revoked")),
            ("decompose", decompose("decompose-revoked")),
        ] {
            let refused = env
                .call_as_member(group, &admin_authz, "core_goal", args)
                .await
                .expect_err(write);
            let refused = refused.to_string();
            assert!(
                refused
                    .contains("the caller's current role on the owner does not admit this write"),
                "{write}: {refused}"
            );
            assert!(
                !refused.contains(hidden.as_str()) && !refused.contains(done.as_str()),
                "{write}: {refused}"
            );
        }
        assert_eq!(env.goal_rows().await?, rows, "nothing is written");
        env.call("core_goal", set("set-owner", None)).await?;
        env.call("core_goal", modify(&edited, "modify-owner"))
            .await?;
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("a revoked administrator declares no relation");
}
