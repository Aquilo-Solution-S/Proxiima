//! The REST projection of the Goal reads over a real store: a closing note,
//! each version's change, the completion offer and both ends of a follow-up
//! answer at `/v1/resources/...` as the resources state them.
#![cfg(feature = "rest")]

mod common;

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use common::{create_core_db, db_url, drop_db, storage};
use proxiima_core::SpiiceServices;
use proxiima_core::catalog::core_tools::goal_reads::{GoalRows, ListGoalsOutput};
use proxiima_core::test_fixtures::authenticated_context;
use proxiima_core::{AuthPath, AuthzContext, Engine, OwnerId, SpiiceRegistry, UserId};
use proxiima_server::{AuthContext, ToolHost};
use proxiima_storage_pg::test_fixtures::TestMemory;
use tower::ServiceExt;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

async fn send(
    router: &Router,
    method: Method,
    uri: &str,
    ctx: &AuthContext,
    body: Option<serde_json::Value>,
) -> TestResult<serde_json::Value> {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(body.map_or_else(Body::empty, |value| Body::from(value.to_string())))?;
    request.extensions_mut().insert(ctx.clone());
    let response = router.clone().oneshot(request).await?;
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
    let text = String::from_utf8_lossy(&bytes);
    if status != StatusCode::OK {
        return Err(format!("{uri}: {status}: {text}").into());
    }
    Ok(serde_json::from_slice(&bytes)?)
}

async fn post(
    router: &Router,
    ctx: &AuthContext,
    action: &str,
    body: serde_json::Value,
) -> TestResult<serde_json::Value> {
    let uri = format!("/v1/tools/core_goal/{action}");
    send(router, Method::POST, &uri, ctx, Some(body)).await
}

async fn get(router: &Router, ctx: &AuthContext, uri: &str) -> TestResult<serde_json::Value> {
    send(router, Method::GET, uri, ctx, None).await
}

fn set(key: &str, follows: Option<&str>) -> serde_json::Value {
    let mut body = serde_json::json!({
        "schema_id": "core/simple-text-v1", "title": key, "text": key, "body": {},
        "idempotency_key": key,
    });
    if let Some(follows) = follows {
        body["follows"] = serde_json::json!(follows);
    }
    body
}

async fn assert_empty_lists(router: &Router, ctx: &AuthContext) -> TestResult {
    for uri in [
        "/v1/resources/goals",
        "/v1/resources/goals?include_text=true",
    ] {
        let page = get(router, ctx, uri).await?;
        assert_eq!(page["goals"], serde_json::json!([]), "{uri}");
        assert!(page.get("omitted").is_none(), "{uri}");
        let decoded: ListGoalsOutput = serde_json::from_value(page)?;
        match decoded.goals {
            GoalRows::Complete(rows) => assert!(rows.is_empty()),
            GoalRows::Compact(rows) => assert!(rows.is_empty()),
        }
    }
    Ok(())
}

async fn assert_compact_list(router: &Router, ctx: &AuthContext, next_series: &str) -> TestResult {
    let compact = get(router, ctx, "/v1/resources/goals").await?;
    assert_eq!(
        compact,
        get(router, ctx, "/v1/resources/goals?include_text=false").await?
    );
    assert!(
        compact["omitted"]
            .as_str()
            .ok_or("recovery hint")?
            .contains("include_text=true")
    );
    assert!(
        compact["goals"]
            .as_array()
            .ok_or("goals")?
            .contains(&serde_json::json!({
                "handle": next_series, "title": "next", "state": "Active",
                "kind": "Goal", "uri": format!("proxiima://goal/{next_series}")
            }))
    );
    let decoded: ListGoalsOutput = serde_json::from_value(compact)?;
    assert!(matches!(decoded.goals, GoalRows::Compact(rows) if !rows.is_empty()));
    Ok(())
}

#[tokio::test]
async fn goal_reads_over_rest_carry_closure_and_follow_ups() -> TestResult {
    let db_name = create_core_db().await?;
    let pg = storage(&db_url(&db_name)).await?;
    let owner = OwnerId::from(UserId::new(uuid::Uuid::now_v7()));
    TestMemory::fact().create(&pg, owner).await?;
    let engine = Arc::new(Engine::new_or_panic_for_tests(
        SpiiceRegistry::new().freeze_or_panic_for_tests(),
        Arc::new(pg.clone()).storage_ports(),
    ));
    let router = proxiima_server::rest::router(
        ToolHost::from_engine(engine, SpiiceServices::default()),
        None,
    );
    let ctx = AuthContext {
        owner,
        authz: authenticated_context(
            AuthzContext::single_owner(&owner, AuthPath::HostBearer)
                .narrowed_to_owner(owner)
                .expect("personal owner narrows"),
        ),
    };
    let result: TestResult = async {
        assert_empty_lists(&router, &ctx).await?;
        let done = post(&router, &ctx, "set", set("done", None)).await?;
        let done_series = done["goal_handle"]
            .as_str()
            .ok_or("goal_handle")?
            .to_owned();
        post(
            &router,
            &ctx,
            "mark_achieved",
            serde_json::json!({
                "goal": done["handle"], "reason": "shipped", "idempotency_key": "done-achieve",
            }),
        )
        .await?;
        let next = post(&router, &ctx, "set", set("next", Some(&done_series))).await?;
        let next_series = next["goal_handle"]
            .as_str()
            .ok_or("goal_handle")?
            .to_owned();

        let followed = get(&router, &ctx, &format!("/v1/resources/goal/{done_series}")).await?;
        assert_eq!(
            followed["change"],
            serde_json::json!({"kind": "achieve", "note": "shipped"})
        );
        assert_eq!(followed["may_mark_achieved"], false, "an Achieved head");
        assert_eq!(followed["follow_ups"][0]["handle"], next_series.as_str());
        let follow_up = get(&router, &ctx, &format!("/v1/resources/goal/{next_series}")).await?;
        assert_eq!(follow_up["follows"], done_series.as_str());
        assert_eq!(follow_up["change"], serde_json::json!({"kind": "set"}));
        assert_eq!(
            follow_up["may_mark_achieved"], true,
            "the owner's open head"
        );

        assert_compact_list(&router, &ctx, &next_series).await?;
        let page = get(&router, &ctx, "/v1/resources/goals?include_text=true").await?;
        assert!(page.get("omitted").is_none());
        let offered: Vec<(String, bool)> = page["goals"]
            .as_array()
            .ok_or("goals")?
            .iter()
            .map(|row| {
                (
                    row["handle"].as_str().unwrap_or_default().to_owned(),
                    row["may_mark_achieved"].as_bool().unwrap_or_default(),
                )
            })
            .collect();
        assert!(offered.contains(&(next_series.clone(), true)), "{page}");
        let decoded: ListGoalsOutput = serde_json::from_value(page)?;
        assert!(matches!(decoded.goals, GoalRows::Complete(rows) if !rows.is_empty()));
        let versions = get(
            &router,
            &ctx,
            &format!("/v1/resources/goal/{done_series}/versions?limit=1"),
        )
        .await?;
        assert_eq!(versions["versions"][0]["change"]["kind"], "achieve");
        assert_eq!(versions["has_more"], true);
        Ok(())
    }
    .await;
    drop(router);
    drop(pg);
    drop_db(&db_name).await?;
    result
}
