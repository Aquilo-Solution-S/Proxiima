//! Search the time of a reading independently of its import time.

use super::{
    AgentMemoryApp, GroupId, OwnerId, Proxiima, Relation, Role, UserId, Uuid, call_test_model_tool,
    clone_split_core_db, seed_group_membership, server_issued_group_space_selector, space_authz,
    storage,
};
use serde_json::{Value, json};

const EARLY: &str = "2021-03-02T11:00:00.123456Z";
const LATE: &str = "2021-03-03T11:00:00Z";

fn ids(page: &Value) -> Vec<Value> {
    page["memories"]
        .as_array()
        .expect("hits")
        .iter()
        .map(|hit| hit["memory"].clone())
        .collect()
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // One import and its two clocks, revisions and spaces.
async fn observation_time_search() -> Result<(), Box<dyn std::error::Error>> {
    let db = clone_split_core_db("proxiima_observation_time")
        .await
        .expect("PG required");
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
    let built = Proxiima::<AgentMemoryApp>::app()
        .configure(|b| {
            b.database_url(db.runtime_url().to_owned())
                .store_number(0)
                .platform_database_url(db.platform_url().to_owned())
                .owner(owner)
                .served_surface(proxiima_core::ServedSurface::All)
        })
        .build()
        .await?;
    let tools = built.host().core_mcp_tools();
    seed_group_membership(&storage(&db).await?, &group, Relation::Admin, &owner).await;
    let authz = space_authz(owner, vec![owner, group], Role::admin());
    let shared = server_issued_group_space_selector(&tools, authz.clone(), owner).await;
    let call = |tool: &'static str, args: Value| {
        call_test_model_tool(&tools, authz.clone(), owner, tool, args)
    };
    let search = |args| call("core_search_memories", args);
    let note = |title: &str, at: &str| json!({"title":title,"body":"entrance counter","observed_at":at,"tags":["library"]});
    let live = call("core_remember", note("Live", LATE)).await?["handle"].clone();
    let imported = call("core_remember", note("Import", EARLY)).await?["handle"].clone();
    let mut group_note = note("Other entrance", EARLY);
    group_note["space"] = json!(shared);
    let other = call("core_remember", group_note).await?["handle"].clone();
    let observed = json!({"time_basis":"observed","order":"recency","tags":["library"]});
    let mut group_args = observed.clone();
    group_args["spaces"] = json!([shared]);
    assert_eq!(ids(&search(group_args).await?), [other]);
    for query in [None, Some("entrance"), Some("ntranc")] {
        let mut args = observed.clone();
        if let Some(text) = query {
            args["query"] = json!(text);
            args["mode"] = json!("lexical");
        }
        let page = search(args.clone()).await?;
        assert_eq!(ids(&page), [live.clone(), imported.clone()], "{page}");
        let hits = &page["memories"];
        assert_eq!(hits[1]["occurred_at"], EARLY);
        assert!(hits[0]["created_at"].is_string() && hits[0]["occurred_at"].is_string());
        let written = &hits[1]["created_at"];
        assert!(written.is_string());
        let mut default = args.clone();
        default.as_object_mut().unwrap().remove("time_basis");
        assert_eq!(
            ids(&search(default).await?),
            [imported.clone(), live.clone()]
        );
        for (at, basis, expected) in [
            (json!(EARLY), "observed", true),
            (json!("2021-03-02T11:00:00.123456001Z"), "observed", false),
            (json!(EARLY), "created", false),
            (written.clone(), "created", true),
            (written.clone(), "observed", false),
        ] {
            args["time_basis"] = json!(basis);
            args["since"] = at.clone();
            args["until"] = at;
            let found = search(args.clone()).await?;
            assert_eq!(ids(&found).contains(&imported), expected, "{args}: {found}");
        }
    }
    let untimed = call(
        "core_remember",
        json!({"title":"Instant","body":"live count"}),
    )
    .await?["handle"]
        .clone();
    let now = search(json!({"time_basis":"observed","order":"recency","limit":1})).await?;
    assert_eq!(ids(&now), [untimed]);
    assert_eq!(
        now["memories"][0]["occurred_at"],
        now["memories"][0]["created_at"]
    );
    let mut tied = vec![imported.clone()];
    for title in ["East", "West", "North", "South"] {
        tied.push(call("core_remember", note(title, EARLY)).await?["handle"].clone());
    }
    tied.sort_by(|a, b| b.as_str().cmp(&a.as_str()));
    for query in [None, Some("entrance")] {
        let mut args = json!({"time_basis":"observed","order":"recency","limit":2,"until":EARLY,"kind":"Fact"});
        if let Some(text) = query {
            args["query"] = json!(text);
        }
        let mut seen = Vec::new();
        loop {
            let page = search(args.clone()).await?;
            seen.extend(ids(&page));
            if page["has_more"] == false {
                break;
            }
            assert!(seen.len() < tied.len());
            args["cursor"] = page["next_cursor"].clone();
            let mut changed = args.clone();
            changed["time_basis"] = json!("created");
            assert!(search(changed).await.is_err());
        }
        assert_eq!(seen, tied);
    }
    let mut revision = note("Corrected", "2021-03-01T11:00:00Z");
    revision["supersedes"] = live.clone();
    revision["idempotency_key"] = json!("correct-reading");
    let replacement = call("core_remember", revision).await?["handle"].clone();
    for query in [None, Some("entrance")] {
        let mut args =
            json!({"time_basis":"observed","order":"recency","since":LATE,"tags":["library"]});
        if let Some(text) = query {
            args["query"] = json!(text);
        }
        assert!(ids(&search(args.clone()).await?).is_empty());
        args["supersession"] = json!("all");
        let page = search(args).await?;
        assert_eq!(ids(&page), std::slice::from_ref(&live));
        assert_eq!(page["memories"][0]["is_current"], false);
    }
    let heads = search(observed).await?;
    assert_eq!(ids(&heads).last(), Some(&replacement));
    // PostgreSQL encodes times before 2000 as negative offsets. Truncating
    // toward zero would include this Fact one nanosecond before it occurred.
    let old = call(
        "core_remember",
        note("Archive", "1999-12-31T23:59:59.999999Z"),
    )
    .await?["handle"]
        .clone();
    let mut bounds = json!({
        "time_basis":"observed", "order":"recency",
        "until":"1999-12-31T23:59:59.999998999Z"
    });
    assert!(ids(&search(bounds.clone()).await?).is_empty());
    bounds["since"] = bounds["until"].clone();
    bounds["until"] = json!("1999-12-31T23:59:59.999999001Z");
    assert_eq!(ids(&search(bounds).await?), [old]);
    for invalid in [
        json!({"kind":"Abstraction"}),
        json!({"since":"2021-03-02T11:00:00.1234560001Z"}),
        json!({"until":"2021-03-02T11:00:00.1234560001+00:00"}),
        json!({"stores":[0,1]}),
        json!({"spaces":[Uuid::now_v7()]}),
    ] {
        let mut args = invalid;
        args["order"] = json!("recency");
        args["time_basis"] = json!("observed");
        assert!(search(args).await.is_err());
    }
    built.shutdown().await;
    Ok(())
}
