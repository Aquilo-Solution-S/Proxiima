//! A Group administrator's achievement is admitted on its stored membership,
//! which the write reads again where it commits
//! (`Proxiima.OwnerAuthority.recheckedAtCommit`). Once that membership is
//! removed or demoted, the authority sealed at authentication still reads the
//! Goal, and the read offers no achievement the write would refuse
//! (`Proxiima.Goals.completionOffered`). A Goal grant of a demoted member
//! does not stand in: the write takes the owner route while the sealed role
//! administers.

use super::*;

/// `may_mark_achieved` of `series` on `who`'s direct read, at the revision
/// `goal`, and on its row of the paged Goal read.
async fn offered(
    tools: &CoreMcpTools,
    authz: &ResolvedAuthz,
    who: OwnerId,
    (series, goal): (&str, &str),
) -> Result<(serde_json::Value, serde_json::Value), Box<dyn std::error::Error>> {
    let read = read_test_model_resource(
        tools,
        authz.clone(),
        who,
        &format!("proxiima://goal/{series}"),
    )
    .await?;
    assert_eq!(read["goal"], goal, "the same revision for {who:?}: {read}");
    let page = read_test_model_resource(
        tools,
        authz.clone(),
        who,
        "proxiima://goals?include_text=true",
    )
    .await?;
    let row = page["goals"]
        .as_array()
        .ok_or("goals")?
        .iter()
        .find(|row| row["handle"] == series)
        .ok_or_else(|| format!("{series} is listed for {who:?}: {page}"))?;
    assert_eq!(row["goal"], goal, "the same listed revision for {who:?}");
    Ok((
        read["may_mark_achieved"].clone(),
        row["may_mark_achieved"].clone(),
    ))
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one story keeps each reader's offer beside the write it predicts"
)]
async fn a_removed_or_demoted_group_admin_is_offered_no_achievement() {
    let db = clone_split_core_db("proxiima_goal_completion_member")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(db.runtime_url().to_owned())
                    .store_number(0)
                    .platform_database_url(db.platform_url().to_owned())
                    .owner(group)
                    .served_surface(proxiima_core::ServedSurface::All)
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let person = || OwnerId::from(UserId::new(Uuid::now_v7()));
        let (admin, removed, demoted, guest) = (person(), person(), person(), person());
        let member = |subject: OwnerId| {
            stored(
                db.name(),
                space_authz(subject, vec![subject, group], Role::admin()),
            )
        };
        let admin_authz = member(admin).await?;
        let removed_authz = member(removed).await?;
        let demoted_authz = member(demoted).await?;
        let guest_authz = space_authz(guest, vec![guest], Role::viewer());
        let created = call_test_model_tool(
            &tools,
            admin_authz.clone(),
            group,
            "core_goal",
            serde_json::json!({
                "action": "set", "schema_id": "core/simple-text-v1",
                "title": "closable", "text": "closable", "body": {},
                "idempotency_key": "closable",
            }),
        )
        .await?;
        let goal = created["handle"].as_str().ok_or("handle")?.to_owned();
        let series = created["goal_handle"]
            .as_str()
            .ok_or("goal_handle")?
            .to_owned();
        let at = (series.as_str(), goal.as_str());
        // The demoted member and the guest each hold a Goal grant that works
        // the Goal.
        for grantee in [demoted, guest] {
            call_test_model_tool(
                &tools,
                admin_authz.clone(),
                group,
                "core_goal",
                serde_json::json!({
                    "action": "grant_access", "goal": series,
                    "subject": grantee.into_inner(), "read_ceiling": "Perspective",
                    "write_ceiling": "Perspective", "works_goals": true, "manage": false,
                }),
            )
            .await?;
        }
        let yes = (serde_json::json!(true), serde_json::json!(true));
        let no = (serde_json::json!(false), serde_json::json!(false));

        // Every stored member and the working guest are offered it.
        for (who, authz) in [
            (admin, &admin_authz),
            (removed, &removed_authz),
            (demoted, &demoted_authz),
            (guest, &guest_authz),
        ] {
            assert_eq!(offered(&tools, authz, who, at).await?, yes, "{who:?}");
        }

        // One member leaves the Group; another is demoted to editor. The
        // authority sealed at authentication still claims Admin on it.
        let pool = sqlx::PgPool::connect(&db_url(db.name())).await?;
        proxiima::testkit::leave_sealed_memberships(&pool, &removed_authz).await?;
        let mut conn = pool.acquire().await?;
        proxiima_storage_pg::replace_group_member_relation(
            &mut conn,
            group.as_group(),
            demoted,
            Relation::Admin,
            Relation::Editor,
        )
        .await?;
        drop(conn);
        pool.close().await;

        // Both still read the same revision and its row, and neither is
        // offered the achievement.
        for (who, authz) in [(removed, &removed_authz), (demoted, &demoted_authz)] {
            assert_eq!(offered(&tools, authz, who, at).await?, no, "{who:?}");
        }
        // As the write each would make is refused, and writes nothing.
        for (who, authz, key) in [
            (removed, &removed_authz, "removed-achieves"),
            (demoted, &demoted_authz, "demoted-achieves"),
        ] {
            call_test_model_tool(
                &tools,
                authz.clone(),
                who,
                "core_goal",
                serde_json::json!({
                    "action": "mark_achieved", "goal": goal, "evidence": [],
                    "idempotency_key": key,
                }),
            )
            .await
            .expect_err("the stored membership no longer admits the achievement");
        }
        // The remaining administrator and the guest are offered it still.
        assert_eq!(offered(&tools, &admin_authz, admin, at).await?, yes);
        assert_eq!(offered(&tools, &guest_authz, guest, at).await?, yes);
        let head = read_test_model_resource(
            &tools,
            admin_authz.clone(),
            group,
            &format!("proxiima://goal/{series}"),
        )
        .await?;
        assert_eq!(
            (&head["goal"], &head["state"]),
            (&serde_json::json!(goal), &serde_json::json!("Active"))
        );
        // The administrator's write, the control, closes the Goal.
        call_test_model_tool(
            &tools,
            admin_authz.clone(),
            group,
            "core_goal",
            serde_json::json!({
                "action": "mark_achieved", "goal": goal, "evidence": [],
                "idempotency_key": "admin-achieves",
            }),
        )
        .await?;
        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("a removed or demoted Group admin is offered no achievement");
}
