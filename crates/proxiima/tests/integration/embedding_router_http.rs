//! `EmbeddingRouterClient` against a gateway on loopback: what each route
//! answer reads as, what it refuses, how long an answer is reused, and what
//! an embedding call sends.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use proxiima::embedding::{EmbeddingRouter, QueryTask};
use proxiima::{EmbeddingRouterClient, EmbeddingRouterConfig, OwnerId};

const TOKEN: &str = "router-test-token";

/// One request the gateway saw.
#[derive(Debug, Clone)]
struct Seen {
    owner: Option<String>,
    revision: Option<String>,
    purpose: Option<String>,
    authorization: Option<String>,
    body: serde_json::Value,
}

#[derive(Default)]
struct Gateway {
    /// The route answer: status and body.
    answer: Mutex<(u16, String)>,
    routes: Mutex<Vec<Seen>>,
    embeds: Mutex<Vec<Seen>>,
    /// While set, a route lookup waits for `release`, holding the answer it
    /// read when it arrived.
    hold: std::sync::atomic::AtomicBool,
    release: tokio::sync::Notify,
    /// While set, every embed call is answered with this status,
    /// `Retry-After` value and body instead of vectors.
    refuse_embeds: Mutex<Option<(u16, Option<&'static str>, String)>>,
}

impl Gateway {
    fn answer(&self, status: u16, body: impl Into<String>) {
        *self.answer.lock().expect("gateway lock") = (status, body.into());
    }

    fn routes(&self) -> Vec<Seen> {
        self.routes.lock().expect("gateway lock").clone()
    }

    fn embeds(&self) -> Vec<Seen> {
        self.embeds.lock().expect("gateway lock").clone()
    }
}

fn seen(headers: &HeaderMap, body: serde_json::Value) -> Seen {
    let text = |name: &str| {
        headers
            .get(name)
            .map(|value| value.to_str().expect("ASCII header").to_owned())
    };
    Seen {
        owner: text(proxiima::embedding::EMBEDDING_OWNER_HEADER),
        revision: text(proxiima::embedding::EMBEDDING_ROUTE_REVISION_HEADER),
        purpose: text(proxiima::embedding::EMBEDDING_PURPOSE_HEADER),
        authorization: text(header::AUTHORIZATION.as_str()),
        body,
    }
}

async fn route(
    State(gateway): State<Arc<Gateway>>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let (status, body) = gateway.answer.lock().expect("gateway lock").clone();
    gateway
        .routes
        .lock()
        .expect("gateway lock")
        .push(seen(&headers, serde_json::json!(query)));
    if gateway.hold.load(std::sync::atomic::Ordering::SeqCst) {
        gateway.release.notified().await;
    }
    let status = StatusCode::from_u16(status).expect("status");
    let mut response = (status, body).into_response();
    if status.is_redirection() {
        response.headers_mut().insert(
            header::LOCATION,
            header::HeaderValue::from_static("http://127.0.0.1:1/elsewhere"),
        );
    }
    response
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct EmbedRequest {
    model: String,
    input: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dimensions: Option<usize>,
}

/// One vector per input, as wide as the request's model says (`m768`, …).
async fn embed(State(gateway): State<Arc<Gateway>>, headers: HeaderMap, body: Bytes) -> Response {
    assert!(body.len() <= 65_536, "test embed request within bound");
    let request: EmbedRequest = serde_json::from_slice(&body).expect("a JSON request");
    let body = serde_json::to_value(&request).expect("serializable request");
    gateway
        .embeds
        .lock()
        .expect("gateway lock")
        .push(seen(&headers, body));
    if let Some((status, retry_after, refusal)) =
        gateway.refuse_embeds.lock().expect("gateway lock").clone()
    {
        let mut response = (StatusCode::from_u16(status).expect("status"), refusal).into_response();
        if let Some(retry_after) = retry_after {
            response.headers_mut().insert(
                header::RETRY_AFTER,
                header::HeaderValue::from_static(retry_after),
            );
        }
        return response;
    }
    let width: usize = request
        .dimensions
        .or_else(|| {
            request
                .model
                .rsplit('m')
                .next()
                .and_then(|width| width.parse().ok())
        })
        .expect("a model named for its width or explicit dimensions");
    let mut vector = vec![0.0_f32; width];
    vector[0] = 1.0;
    let data: Vec<_> = request
        .input
        .iter()
        .enumerate()
        .map(|(index, _)| serde_json::json!({"index": index, "embedding": vector}))
        .collect();
    (
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::json!({ "data": data }).to_string(),
    )
        .into_response()
}

/// A gateway on loopback, stopped on drop.
struct Running {
    gateway: Arc<Gateway>,
    base: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Running {
    async fn start() -> Self {
        let gateway = Arc::new(Gateway::default());
        let app = axum::Router::new()
            .route("/v1/embeddings/route", axum::routing::get(route))
            .route("/v1/embeddings", axum::routing::post(embed))
            .with_state(gateway.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind gateway");
        let addr = listener.local_addr().expect("gateway address");
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("gateway serves");
        });
        Self {
            gateway,
            base: format!("http://{addr}/v1/"),
            task,
        }
    }

    fn client(&self, ttl: Duration) -> EmbeddingRouterClient {
        EmbeddingRouterClient::new(
            EmbeddingRouterConfig::new(self.base.clone(), Some(TOKEN.to_owned()))
                .with_cache_ttl(ttl)
                .with_timeout(Duration::from_secs(30)),
        )
        .expect("a loopback gateway")
    }
}

fn owner() -> OwnerId {
    OwnerId::new(uuid::Uuid::now_v7())
}

fn target(model: &str, dim: usize) -> serde_json::Value {
    serde_json::json!({ "model_id": model, "dim": dim })
}

fn route_body(
    current: Option<serde_json::Value>,
    next: Option<serde_json::Value>,
    revision: u64,
) -> String {
    serde_json::json!({
        "current": current.unwrap_or_default(),
        "next": next.unwrap_or_default(),
        "revision": revision,
    })
    .to_string()
}

const LONG: Duration = Duration::from_secs(3600);

/// `Proxiima.Embeddings.routeOfTargets`: the targets an answer carries name
/// the route, and every lookup names its Owner and carries the token.
#[tokio::test]
async fn a_route_answer_names_the_owners_route() {
    let running = Running::start().await;
    let client = running.client(LONG);
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../core/tests/ledger_vectors.json"))
            .expect("ledger vectors");
    for row in vectors["Proxiima.Embeddings.routeOfTargets"]
        .as_array()
        .expect("route vectors")
    {
        let has = |index: usize| row["in"][index].as_bool().expect("presence");
        running.gateway.answer(
            200,
            route_body(
                has(0).then(|| target("m768", 768)),
                has(1).then(|| target("m1024", 1024)),
                1,
            ),
        );
        let owner = owner();
        let route = client.route(&owner).await.expect("a valid answer");
        let shape = match (route.current_client(), route.next_client()) {
            (None, None) => "absent",
            (Some(_), None) => "current",
            (None, Some(_)) => "nextOnly",
            (Some(_), Some(_)) => "moving",
        };
        assert_eq!(row["out"], shape, "{row}");
        let lookup = running.gateway.routes().pop().expect("a lookup");
        assert_eq!(lookup.body, format!("owner={}", owner.into_inner()));
        assert_eq!(lookup.authorization, Some(format!("Bearer {TOKEN}")));
    }
}

/// Every answer but a `200` with a valid body is an error, never a route
/// without a model, and an error is not kept: the next lookup asks again.
#[tokio::test]
async fn an_invalid_answer_is_refused() {
    let running = Running::start().await;
    let client = running.client(LONG);
    let valid = route_body(Some(target("m768", 768)), None, 1);
    let mut cases: Vec<(&str, u16, String)> = vec![
        (
            "a move within one space",
            200,
            route_body(Some(target("m768", 768)), Some(target("m768", 768)), 1),
        ),
        (
            "an unindexed width",
            200,
            route_body(Some(target("m512", 512)), None, 1),
        ),
        (
            "a blank model",
            200,
            route_body(Some(target(" ", 768)), None, 1),
        ),
        (
            "an input cap below the floor",
            200,
            route_body(
                Some(serde_json::json!({"model_id": "m768", "dim": 768, "max_input_chars": 4094})),
                None,
                1,
            ),
        ),
        (
            "an instruction without the placeholder",
            200,
            route_body(
                Some(
                    serde_json::json!({"model_id": "m768", "dim": 768, "query_instruction": "no query"}),
                ),
                None,
                1,
            ),
        ),
        (
            "an unknown target field",
            200,
            route_body(
                Some(serde_json::json!({"model_id": "m768", "dim": 768, "pool": "a"})),
                None,
                1,
            ),
        ),
        (
            "an unknown route field",
            200,
            r#"{"current":null,"next":null,"revision":1,"fallback":true}"#.to_owned(),
        ),
        (
            "no revision",
            200,
            r#"{"current":null,"next":null}"#.to_owned(),
        ),
        ("no targets", 200, r#"{"revision":1}"#.to_owned()),
        (
            "no next target",
            200,
            r#"{"current":null,"revision":1}"#.to_owned(),
        ),
        (
            "no current target",
            200,
            r#"{"next":null,"revision":1}"#.to_owned(),
        ),
        ("malformed JSON", 200, "{".to_owned()),
        (
            "an oversized answer",
            200,
            route_body(Some(target(&"m".repeat(70_000), 768)), None, 1),
        ),
        ("a redirect", 302, String::new()),
    ];
    for status in [401, 403, 404, 500] {
        cases.push(("a refusing status", status, valid.clone()));
    }
    for (case, status, body) in cases {
        running.gateway.answer(status, body);
        let owner = owner();
        let err = client.route(&owner).await.map(|_| ()).expect_err(case);
        assert!(
            err.to_string().contains(&owner.to_string()),
            "{case}: {err}"
        );
        running.gateway.answer(200, valid.clone());
        let route = client
            .route(&owner)
            .await
            .expect("the next lookup asks again");
        assert!(route.current_client().is_some(), "{case}");
    }
}

/// An answer is reused for its time to live, a newer revision is read once
/// the Owner is invalidated, and a target named again keeps its client.
#[tokio::test]
async fn an_answer_is_reused_until_it_expires_or_is_invalidated() {
    let running = Running::start().await;
    let owner = owner();
    running
        .gateway
        .answer(200, route_body(Some(target("m768", 768)), None, 1));

    let kept = running.client(LONG);
    let first = kept.route(&owner).await.expect("route");
    let again = kept.route(&owner).await.expect("route");
    assert_eq!(
        running.gateway.routes().len(),
        1,
        "the second lookup is a hit"
    );
    let same = |a: &proxiima::embedding::EmbeddingRoute,
                b: &proxiima::embedding::EmbeddingRoute| {
        a.current_client()
            .zip(b.current_client())
            .is_some_and(|(a, b)| a.same_client(b))
    };
    assert!(same(&first, &again));

    running.gateway.answer(
        200,
        route_body(Some(target("m768", 768)), Some(target("m1024", 1024)), 2),
    );
    assert!(
        kept.route(&owner)
            .await
            .expect("route")
            .next_client()
            .is_none()
    );
    kept.invalidate_owner(&owner);
    let moved = kept.route(&owner).await.expect("route");
    assert_eq!(running.gateway.routes().len(), 2);
    assert!(moved.next_client().is_some(), "revision 2 is read");
    assert!(
        !same(&first, &moved),
        "an invalidated Owner gets new clients"
    );

    let expiring = running.client(Duration::ZERO);
    let before = expiring.route(&owner).await.expect("route");
    let after = expiring.route(&owner).await.expect("route");
    assert_eq!(
        running.gateway.routes().len(),
        4,
        "an expired answer is asked again"
    );
    assert!(
        same(&before, &after),
        "a target named again keeps its client"
    );
    running
        .gateway
        .answer(200, route_body(Some(target("m1024", 1024)), None, 3));
    let changed = expiring.route(&owner).await.expect("route");
    assert!(!same(&after, &changed), "a new target gets a new client");

    kept.clear_cache();
    kept.route(&owner).await.expect("route");
    assert_eq!(
        running.gateway.routes().len(),
        6,
        "a cleared cache asks again"
    );
}

/// An answer that names both targets as `null` is the absent route; one
/// that leaves either out is refused (`an_invalid_answer_is_refused`).
#[tokio::test]
async fn an_answer_of_two_null_targets_is_the_absent_route() {
    let running = Running::start().await;
    let client = running.client(LONG);
    running
        .gateway
        .answer(200, r#"{"current":null,"next":null,"revision":1}"#);
    let route = client.route(&owner()).await.expect("a valid answer");
    assert!(route.current_client().is_none() && route.next_client().is_none());
}

/// A lagging gateway answer never moves an Owner back to a retired model:
/// after revision 2, revision 1 is refused even once revision 2 has
/// expired, until the gateway answers revision 2 again or the host
/// invalidates the Owner.
#[tokio::test]
async fn a_lagging_revision_never_rolls_an_owner_back() {
    let running = Running::start().await;
    // Every answer expires at once, so each route call asks the gateway.
    let client = running.client(Duration::ZERO);
    let owner = owner();
    let model = |route: &proxiima::embedding::EmbeddingRoute| {
        route
            .current_client()
            .expect("a current client")
            .space()
            .model_id()
            .to_owned()
    };
    let newer = route_body(Some(target("m1024", 1024)), None, 2);
    let older = route_body(Some(target("m768", 768)), None, 1);
    running.gateway.answer(200, newer.clone());
    client.route(&owner).await.expect("revision 2");

    running.gateway.answer(200, older.clone());
    for _ in 0..2 {
        let err = client
            .route(&owner)
            .await
            .map(|_| ())
            .expect_err("revision 1 after revision 2");
        assert!(
            err.to_string().contains("revision 1 after revision 2"),
            "{err}"
        );
    }
    running.gateway.answer(200, newer);
    let caught_up = client.route(&owner).await.expect("revision 2 again");
    assert_eq!(model(&caught_up), "m1024");

    running.gateway.answer(200, older);
    client
        .route(&owner)
        .await
        .map(|_| ())
        .expect_err("revision 2 is still kept");
    client.invalidate_owner(&owner);
    let reset = client
        .route(&owner)
        .await
        .expect("an invalidated Owner takes the gateway's revision");
    assert_eq!(model(&reset), "m768");
}

/// A revision above the signed 64-bit range the store keeps is refused before
/// it is kept, so it cannot block the gateway's next valid answer.
#[tokio::test]
async fn a_revision_beyond_the_stored_range_is_refused_and_not_kept() {
    let running = Running::start().await;
    let client = running.client(LONG);
    let owner = owner();
    let too_large = proxiima::embedding_router_http::MAX_ROUTE_REVISION + 1;
    assert_eq!(too_large, 9_223_372_036_854_775_808);
    running
        .gateway
        .answer(200, route_body(Some(target("m768", 768)), None, too_large));
    let err = client
        .route(&owner)
        .await
        .map(|_| ())
        .expect_err("a revision beyond i64::MAX");
    assert!(
        err.to_string().contains("largest storable revision"),
        "{err}"
    );
    running
        .gateway
        .answer(200, route_body(Some(target("m768", 768)), None, 1));
    let route = client
        .route(&owner)
        .await
        .expect("the refused revision was not kept");
    assert_eq!(route.revision(), Some(1));
}

/// An answer at the same revision must name the same normalized `current` and
/// `next` targets in their respective positions: a conflicting answer (a
/// different model, an absent route, swapped positions, or changed options) is
/// refused while keeping the prior revision intact.
#[tokio::test]
async fn a_conflicting_answer_at_the_same_revision_is_refused() {
    let running = Running::start().await;
    let client = running.client(Duration::ZERO);
    let owner = owner();
    let initial = route_body(Some(target("m768", 768)), None, 2);
    running.gateway.answer(200, initial.clone());
    let first = client.route(&owner).await.expect("initial revision 2");
    assert_eq!(
        first.current_client().expect("current").space().model_id(),
        "m768"
    );

    // Equivalent normalized defaults at the same revision refresh cleanly.
    running.gateway.answer(
        200,
        route_body(
            Some(serde_json::json!({
                "model_id": "m768",
                "dim": 768,
                "matryoshka": false,
                "max_input_chars": 16384,
                "query_instruction": null
            })),
            None,
            2,
        ),
    );
    let refreshed = client
        .route(&owner)
        .await
        .expect("normalized equivalent targets at same revision");
    assert!(
        first
            .current_client()
            .zip(refreshed.current_client())
            .is_some_and(|(a, b)| a.same_client(b)),
        "equivalent refresh reuses the client"
    );

    // Conflicting answers at the same revision are refused and never overwrite.
    for (case, body) in [
        ("absent route", route_body(None, None, 2)),
        (
            "different model",
            route_body(Some(target("m1024", 1024)), None, 2),
        ),
        (
            "moved to next",
            route_body(None, Some(target("m768", 768)), 2),
        ),
        (
            "added next",
            route_body(Some(target("m768", 768)), Some(target("m1024", 1024)), 2),
        ),
        (
            "changed query instruction",
            route_body(
                Some(serde_json::json!({
                    "model_id": "m768",
                    "dim": 768,
                    "query_instruction": "Query: {query}"
                })),
                None,
                2,
            ),
        ),
    ] {
        running.gateway.answer(200, body);
        let err = client.route(&owner).await.map(|_| ()).expect_err(case);
        assert!(
            err.to_string().contains("different targets for revision 2"),
            "{case}: {err}"
        );
    }

    // The prior revision 2 route is still kept until matching targets, a
    // higher revision, or an invalidation arrives.
    running.gateway.answer(200, initial);
    let restored = client
        .route(&owner)
        .await
        .expect("matching targets at revision 2 still succeed");
    assert_eq!(
        restored
            .current_client()
            .expect("current")
            .space()
            .model_id(),
        "m768"
    );
    running.gateway.answer(200, route_body(None, None, 3));
    let raised = client
        .route(&owner)
        .await
        .expect("raising the revision accepts the absent route");
    assert!(raised.current_client().is_none() && raised.next_client().is_none());
}

/// A lookup the host's invalidation overtakes is asked again: its caller
/// gets the gateway's answer from after the invalidation, not the one in
/// flight when it came.
#[tokio::test]
async fn an_invalidated_lookup_answers_from_after_the_invalidation() {
    let running = Running::start().await;
    let client = running.client(LONG);
    let owner = owner();
    running
        .gateway
        .answer(200, route_body(Some(target("m768", 768)), None, 1));
    running
        .gateway
        .hold
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let invalidate = async {
        tokio::time::timeout(Duration::from_secs(30), async {
            while running.gateway.routes().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the lookup reaches the gateway");
        // The held lookup answers revision 1; the next one answers 2.
        running
            .gateway
            .answer(200, route_body(Some(target("m1024", 1024)), None, 2));
        running
            .gateway
            .hold
            .store(false, std::sync::atomic::Ordering::SeqCst);
        client.invalidate_owner(&owner);
        running.gateway.release.notify_one();
    };
    let (route, ()) = tokio::join!(client.route(&owner), invalidate);
    let route = route.expect("the lookup after the invalidation answers");
    assert_eq!(
        route.current_client().expect("current").space().model_id(),
        "m1024"
    );
    assert_eq!(running.gateway.routes().len(), 2, "asked again once");
}

/// Lookups of one Owner that overlap share one request.
#[tokio::test]
async fn overlapping_lookups_share_one_request() {
    let running = Running::start().await;
    let client = running.client(Duration::ZERO);
    let owner = owner();
    running
        .gateway
        .answer(200, route_body(Some(target("m768", 768)), None, 1));
    running
        .gateway
        .hold
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let release = async {
        tokio::time::timeout(Duration::from_secs(30), async {
            while running.gateway.routes().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the lookup reaches the gateway");
        running.gateway.release.notify_one();
    };
    let (first, second, ()) = tokio::join!(client.route(&owner), client.route(&owner), release);
    assert!(first.is_ok() && second.is_ok());
    assert_eq!(running.gateway.routes().len(), 1);
}

/// Dropping a caller mid-lookup leaves the spawned request free to finish and
/// clear its slot so a later caller never wedges on a half-polled future.
#[tokio::test]
async fn a_dropped_lookup_does_not_wedge_later_callers() {
    let running = Running::start().await;
    let client = running.client(LONG);
    let owner = owner();
    running.gateway.answer(
        200,
        route_body(
            Some(serde_json::json!({
                "model_id": "m768",
                "dim": 768,
                "max_input_chars": null,
                "query_instruction": null
            })),
            None,
            1,
        ),
    );
    running
        .gateway
        .hold
        .store(true, std::sync::atomic::Ordering::SeqCst);
    {
        let mut first = Box::pin(client.route(&owner));
        tokio::select! {
            _ = &mut first => panic!("held gateway should not answer before release"),
            () = async {
                tokio::time::timeout(Duration::from_secs(30), async {
                    while running.gateway.routes().is_empty() {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("the lookup reaches the gateway");
            } => {}
        }
        // Dropping `first` here cancels the caller while the HTTP response is held.
    }
    running.gateway.release.notify_one();
    let route = tokio::time::timeout(Duration::from_secs(10), client.route(&owner))
        .await
        .expect("later caller must not wedge after a dropped caller")
        .expect("route succeeds with explicit null max_input_chars");
    assert_eq!(
        route.current_client().expect("current").space().model_id(),
        "m768"
    );
}

/// Invalidating unrelated Owners never discards or restarts another Owner's
/// in-flight route lookup.
#[tokio::test]
async fn invalidating_another_owner_does_not_restart_an_in_flight_lookup() {
    let running = Running::start().await;
    let client = running.client(LONG);
    let owner_a = owner();
    let owner_b = owner();
    running
        .gateway
        .answer(200, route_body(Some(target("m768", 768)), None, 1));
    running
        .gateway
        .hold
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let invalidate_others = async {
        tokio::time::timeout(Duration::from_secs(30), async {
            while running.gateway.routes().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("owner_a lookup reaches the gateway");
        for _ in 0..8 {
            client.invalidate_owner(&owner_b);
        }
        running.gateway.release.notify_one();
    };
    let (route, ()) = tokio::join!(client.route(&owner_a), invalidate_others);
    let route = route.expect("owner_a succeeds without exhausting retries");
    assert_eq!(
        route.current_client().expect("current").space().model_id(),
        "m768"
    );
    assert_eq!(
        running.gateway.routes().len(),
        1,
        "owner_a needed only one gateway request"
    );
}

/// Each embedding call names the Owner and carries the token; a search
/// query also names its purpose and is worded by the target's instruction.
#[tokio::test]
async fn an_embedding_call_names_its_owner() {
    let running = Running::start().await;
    let client = running.client(LONG);
    let owner = owner();
    running.gateway.answer(
        200,
        route_body(
            Some(serde_json::json!({
                "model_id": "m768", "dim": 768, "query_instruction": "Query: {query}"
            })),
            None,
            1,
        ),
    );
    let route = client.route(&owner).await.expect("route");
    let bound = route.current_client().expect("a current client");
    bound.embed("stored text").await.expect("an indexing call");
    bound
        .embed_query("needle", QueryTask::DEFAULT)
        .await
        .expect("a query");
    let embeds = running.gateway.embeds();
    assert_eq!(embeds.len(), 2);
    for (call, purpose, input) in [
        (&embeds[0], None, "stored text"),
        (&embeds[1], Some("search"), "Query: needle"),
    ] {
        assert_eq!(call.owner, Some(owner.into_inner().to_string()));
        assert_eq!(call.authorization, Some(format!("Bearer {TOKEN}")));
        assert_eq!(call.purpose.as_deref(), purpose);
        assert_eq!(call.body["model"], "m768");
        assert_eq!(call.body["input"], serde_json::json!([input]));
    }
}

/// Non-`owner` query parameters on the configured base URL pass through on
/// route lookups alongside the requested `owner` parameter.
#[tokio::test]
async fn base_url_query_parameters_pass_through_to_route_lookups() {
    let running = Running::start().await;
    running
        .gateway
        .answer(200, route_body(Some(target("m768", 768)), None, 1));
    let client = EmbeddingRouterClient::new(
        EmbeddingRouterConfig::new(
            format!("{}?tenant=alpha", running.base),
            Some(TOKEN.to_owned()),
        )
        .with_cache_ttl(LONG)
        .with_timeout(Duration::from_secs(30)),
    )
    .expect("base URL with non-owner query parameters");
    let owner = owner();
    let route = client.route(&owner).await.expect("route");
    let lookup = running.gateway.routes().pop().expect("a lookup");
    assert_eq!(
        lookup.body,
        format!("tenant=alpha&owner={}", owner.into_inner())
    );
    route
        .current_client()
        .expect("current client")
        .embed("hello")
        .await
        .expect("embed succeeds with base query parameter");
}

/// The client refuses a gateway it must not send memory content to, or a base
/// URL carrying a preconfigured `owner` query parameter.
#[test]
fn a_client_needs_a_permitted_gateway() {
    for (base, token) in [
        ("http://gateway.example/v1", None),
        ("https://gateway.example/v1#part", None),
        (
            "https://gateway.example/v1?owner=00000000-0000-0000-0000-000000000001",
            None,
        ),
        (
            "https://gateway.example/v1?tenant=alpha&owner=00000000-0000-0000-0000-000000000001",
            None,
        ),
        (
            "https://gateway.example/v1?%6Fwner=00000000-0000-0000-0000-000000000001",
            None,
        ),
        (
            "https://gateway.example/v1?Owner=00000000-0000-0000-0000-000000000001",
            None,
        ),
        ("https://gateway.example/v1", Some(" ")),
    ] {
        let config = EmbeddingRouterConfig::new(base, token.map(str::to_owned));
        assert!(EmbeddingRouterClient::new(config).is_err(), "{base}");
    }
    let empty =
        EmbeddingRouterConfig::new("https://gateway.example/v1", None).with_cache_capacity(0);
    assert!(EmbeddingRouterClient::new(empty).is_err());
    let debug = format!(
        "{:?}",
        EmbeddingRouterConfig::new("https://gateway.example/v1", Some(TOKEN.to_owned()))
    );
    assert!(!debug.contains(TOKEN), "{debug}");
}

/// Moving one model across widths requires distinguishable `/embeddings`
/// requests: when both targets leave `matryoshka` false, neither sends
/// `dimensions` and the route is refused. Enabling `matryoshka` on either or
/// both targets, or moving to a different model, stays valid.
#[tokio::test]
async fn same_model_move_requires_distinguishable_requests() {
    let running = Running::start().await;
    let client = running.client(Duration::ZERO);
    let owner = owner();

    // Both matryoshka false (defaulted or explicit): refused.
    for body in [
        route_body(Some(target("m768", 768)), Some(target("m768", 1024)), 1),
        route_body(
            Some(serde_json::json!({ "model_id": "m768", "dim": 768, "matryoshka": false })),
            Some(serde_json::json!({ "model_id": "m768", "dim": 1024, "matryoshka": false })),
            1,
        ),
    ] {
        running.gateway.answer(200, body);
        let err = client
            .route(&owner)
            .await
            .expect_err("indistinguishable same-model move must be refused");
        assert!(err.to_string().contains("matryoshka"), "{err}");
    }

    // One side matryoshka true, other false: valid, and requests differ on `dimensions`.
    running.gateway.answer(
        200,
        route_body(
            Some(serde_json::json!({ "model_id": "m768", "dim": 768, "matryoshka": false })),
            Some(serde_json::json!({ "model_id": "m768", "dim": 1024, "matryoshka": true })),
            2,
        ),
    );
    let route = client.route(&owner).await.expect("distinguishable move");
    route
        .current_client()
        .expect("current")
        .embed("hello")
        .await
        .expect("current embed");
    route
        .next_client()
        .expect("next")
        .embed("hello")
        .await
        .expect("next embed");
    let embeds = running.gateway.embeds();
    assert_eq!(embeds.len(), 2);
    assert!(embeds[0].body.get("dimensions").is_none());
    assert_eq!(embeds[1].body["dimensions"], serde_json::json!(1024));

    // Reversed (current matryoshka true, next false), both true, and different models: all valid.
    for (rev, current, next) in [
        (
            3,
            serde_json::json!({ "model_id": "m1024", "dim": 768, "matryoshka": true }),
            serde_json::json!({ "model_id": "m1024", "dim": 1024, "matryoshka": false }),
        ),
        (
            4,
            serde_json::json!({ "model_id": "m", "dim": 768, "matryoshka": true }),
            serde_json::json!({ "model_id": "m", "dim": 1024, "matryoshka": true }),
        ),
        (5, target("m768", 768), target("m1024", 1024)),
    ] {
        running
            .gateway
            .answer(200, route_body(Some(current), Some(next), rev));
        client
            .route(&owner)
            .await
            .expect("distinguishable moving route accepted");
    }
}

/// All Owner targets built by one [`EmbeddingRouterClient`] share a single
/// underlying HTTP connection pool instead of opening a separate pool per
/// Owner.
#[tokio::test]
async fn distinct_owners_share_one_http_connection_pool() {
    use std::collections::BTreeSet;
    use std::net::SocketAddr;

    use axum::extract::ConnectInfo;

    let embed_peers: Arc<Mutex<BTreeSet<SocketAddr>>> = Arc::new(Mutex::new(BTreeSet::new()));
    let route_peers = embed_peers.clone();
    let app = axum::Router::new()
        .route(
            "/embeddings/route",
            axum::routing::get(|| async {
                (
                    StatusCode::OK,
                    route_body(Some(target("m768", 768)), None, 1),
                )
            }),
        )
        .route(
            "/embeddings",
            axum::routing::post(
                move |ConnectInfo(peer): ConnectInfo<SocketAddr>, _body: Bytes| {
                    let peers = route_peers.clone();
                    async move {
                        peers.lock().expect("peers lock").insert(peer);
                        (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "application/json")],
                            serde_json::json!({
                                "data": [{ "index": 0, "embedding": vec![0.25_f32; 768] }]
                            })
                            .to_string(),
                        )
                    }
                },
            ),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let task = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });

    let router = EmbeddingRouterClient::new(
        EmbeddingRouterConfig::new(format!("http://{addr}"), Some(TOKEN.to_owned()))
            .with_cache_ttl(LONG)
            .with_timeout(Duration::from_secs(30)),
    )
    .expect("router");

    let owner_a = owner();
    let owner_b = owner();
    let owner_c = owner();
    for o in [owner_a, owner_b, owner_c] {
        let route = router.route(&o).await.expect("route");
        route
            .current_client()
            .expect("current")
            .embed("shared transport probe")
            .await
            .expect("embed");
    }

    let unique_peers = embed_peers.lock().expect("peers lock").len();
    assert_eq!(
        unique_peers, 1,
        "distinct Owner targets must reuse one shared keep-alive connection pool (saw {unique_peers} client sockets)"
    );
    task.abort();
}

/// A route response with thousands of `{query}` placeholders would amplify a
/// valid 512-character query into tens of megabytes per Owner; refuse it at
/// route parsing before any expansion allocates.
#[tokio::test]
async fn route_target_refuses_amplifying_query_instruction() {
    let running = Running::start().await;
    let client = running.client(Duration::ZERO);
    let owner = owner();
    let bomb = "{query}".repeat(9_000);
    running.gateway.answer(
        200,
        route_body(
            Some(serde_json::json!({
                "model_id": "m768",
                "dim": 768,
                "query_instruction": bomb,
            })),
            None,
            1,
        ),
    );
    let err = client
        .route(&owner)
        .await
        .expect_err("placeholder-amplifying query_instruction must be refused");
    assert!(err.to_string().contains("expands"), "{err}");
}

/// Distinct-owner route lookups are bounded by `max_in_flight_lookups` so a
/// slow gateway cannot accumulate unbounded tasks/sockets, while concurrent
/// lookups for an already-in-flight owner deduplicate without needing another
/// slot and cancelled waiters never spawn a request.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn route_lookups_bound_concurrent_distinct_owners_while_deduplicating_same_owner() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let total_requests = Arc::new(AtomicUsize::new(0));
    let two_in_flight = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());

    let active_h = Arc::clone(&active);
    let peak_h = Arc::clone(&peak);
    let total_h = Arc::clone(&total_requests);
    let two_h = Arc::clone(&two_in_flight);
    let release_h = Arc::clone(&release);

    let app = axum::Router::new().route(
        "/embeddings/route",
        axum::routing::get(move || {
            let active = Arc::clone(&active_h);
            let peak = Arc::clone(&peak_h);
            let total = Arc::clone(&total_h);
            let two = Arc::clone(&two_h);
            let release = Arc::clone(&release_h);
            async move {
                total.fetch_add(1, Ordering::SeqCst);
                let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(cur, Ordering::SeqCst);
                if cur == 2 {
                    two.notify_waiters();
                }
                release.notified().await;
                active.fetch_sub(1, Ordering::SeqCst);
                (
                    axum::http::StatusCode::OK,
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    route_body(Some(target("m768", 768)), None, 1),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = EmbeddingRouterClient::new(
        EmbeddingRouterConfig::new(format!("http://{addr}"), Some(TOKEN.to_owned()))
            .with_cache_ttl(LONG)
            .with_timeout(Duration::from_secs(10))
            .with_max_in_flight_lookups(2),
    )
    .expect("router");

    let owner_a = owner();
    let owner_b = owner();
    let owner_c = owner();
    let owner_d = owner();

    // Start two distinct-owner lookups to fill both in-flight slots.
    let task_a = tokio::spawn({
        let client = client.clone();
        async move { client.route(&owner_a).await }
    });
    let task_b = tokio::spawn({
        let client = client.clone();
        async move { client.route(&owner_b).await }
    });
    tokio::time::timeout(Duration::from_secs(5), two_in_flight.notified())
        .await
        .expect("2 distinct lookups reached the gateway");

    // A duplicate lookup for owner_a must join the existing in-flight fetch
    // without consuming a 3rd slot; a 3rd distinct owner (owner_c) waits on
    // the semaphore and a 4th (owner_d) is cancelled while waiting.
    let task_a_dup = tokio::spawn({
        let client = client.clone();
        async move { client.route(&owner_a).await }
    });
    let task_c = tokio::spawn({
        let client = client.clone();
        async move { client.route(&owner_c).await }
    });
    let task_d = tokio::spawn({
        let client = client.clone();
        async move { client.route(&owner_d).await }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        peak.load(Ordering::SeqCst),
        2,
        "never more than max_in_flight_lookups=2 concurrent distinct lookups"
    );
    assert_eq!(
        total_requests.load(Ordering::SeqCst),
        2,
        "owner_a duplicate joined in-flight and queued owners have not spawned"
    );

    // Cancel queued owner_d before releasing the gate; it must never hit the gateway.
    task_d.abort();
    let _ = task_d.await;

    // Release owner_a + owner_b (and then owner_c once it enters).
    release.notify_waiters();
    tokio::time::sleep(Duration::from_millis(50)).await;
    release.notify_waiters();

    assert!(task_a.await.expect("a").is_ok());
    assert!(task_a_dup.await.expect("a dup").is_ok());
    assert!(task_b.await.expect("b").is_ok());
    assert!(task_c.await.expect("c").is_ok());
    assert_eq!(peak.load(Ordering::SeqCst), 2);
    assert_eq!(
        total_requests.load(Ordering::SeqCst),
        3,
        "exactly 3 gateway calls: owner_a (deduped), owner_b, owner_c (cancelled owner_d never ran)"
    );
    server.abort();
}

/// Under saturation (`max_in_flight_lookups = 1`) with `cache_ttl = 0`, two
/// concurrent callers for the same owner B arriving while owner A holds the
/// only slot must coalesce onto ONE queued lookup so releasing slot 1 sends
/// only a single HTTP GET for owner B — even when that GET fails.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn concurrent_same_owner_waiters_coalesce_under_saturation_even_on_zero_ttl_failure() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    let holder_owner = owner();
    let queued_owner = owner();
    let holder_query = format!("owner={}", holder_owner.into_inner());
    let queued_query = format!("owner={}", queued_owner.into_inner());

    let holder_entered = Arc::new(Notify::new());
    let release_holder = Arc::new(Notify::new());
    let queued_requests = Arc::new(AtomicUsize::new(0));

    let entered_h = Arc::clone(&holder_entered);
    let release_h = Arc::clone(&release_holder);
    let requests_h = Arc::clone(&queued_requests);

    let app = axum::Router::new().route(
        "/embeddings/route",
        axum::routing::get(move |uri: axum::http::Uri| {
            let entered = Arc::clone(&entered_h);
            let release = Arc::clone(&release_h);
            let requests = Arc::clone(&requests_h);
            let holder_q = holder_query.clone();
            let queued_q = queued_query.clone();
            async move {
                let query = uri.query().unwrap_or_default();
                if query == holder_q {
                    entered.notify_waiters();
                    release.notified().await;
                    (
                        axum::http::StatusCode::OK,
                        [(axum::http::header::CONTENT_TYPE, "application/json")],
                        route_body(Some(target("m768", 768)), None, 1),
                    )
                } else if query == queued_q {
                    requests.fetch_add(1, Ordering::SeqCst);
                    (
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        [(axum::http::header::CONTENT_TYPE, "text/plain")],
                        "gateway failure".to_owned(),
                    )
                } else {
                    panic!("unexpected query {query}");
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = EmbeddingRouterClient::new(
        EmbeddingRouterConfig::new(format!("http://{addr}"), Some(TOKEN.to_owned()))
            .with_cache_ttl(Duration::ZERO)
            .with_timeout(Duration::from_secs(10))
            .with_max_in_flight_lookups(1),
    )
    .expect("router");

    let task_holder = tokio::spawn({
        let client = client.clone();
        async move { client.route(&holder_owner).await }
    });
    tokio::time::timeout(Duration::from_secs(5), holder_entered.notified())
        .await
        .expect("holder_owner holds slot 1");

    // Queue two concurrent callers for queued_owner while slot 1 is occupied.
    let task_q1 = tokio::spawn({
        let client = client.clone();
        async move { client.route(&queued_owner).await }
    });
    let task_q2 = tokio::spawn({
        let client = client.clone();
        async move { client.route(&queued_owner).await }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(queued_requests.load(Ordering::SeqCst), 0);

    release_holder.notify_waiters();
    assert!(task_holder.await.expect("holder").is_ok());
    assert!(task_q1.await.expect("q1").is_err());
    assert!(task_q2.await.expect("q2").is_err());
    assert_eq!(
        queued_requests.load(Ordering::SeqCst),
        1,
        "queued callers for the same owner must coalesce into a single gateway GET even on 0-TTL failure"
    );
    server.abort();
}

/// Waiting for a saturated gateway slot and running the HTTP exchange share one
/// `timeout` deadline so a queued lookup cannot take nearly `2 * timeout`.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn queued_route_lookup_shares_one_timeout_across_admission_and_http() {
    use tokio::sync::Notify;

    let holder_owner = owner();
    let queued_owner = owner();
    let holder_query = format!("owner={}", holder_owner.into_inner());
    let queued_query = format!("owner={}", queued_owner.into_inner());

    let holder_entered = Arc::new(Notify::new());
    let release_holder = Arc::new(Notify::new());
    let entered_h = Arc::clone(&holder_entered);
    let release_h = Arc::clone(&release_holder);

    let app = axum::Router::new().route(
        "/embeddings/route",
        axum::routing::get(move |uri: axum::http::Uri| {
            let entered = Arc::clone(&entered_h);
            let release = Arc::clone(&release_h);
            let holder_q = holder_query.clone();
            let queued_q = queued_query.clone();
            async move {
                let query = uri.query().unwrap_or_default();
                if query == holder_q {
                    entered.notify_waiters();
                    release.notified().await;
                } else if query == queued_q {
                    // Shorter than the 600ms configured timeout on its own, but
                    // exceeds the remaining budget after the 250ms queue wait.
                    tokio::time::sleep(Duration::from_millis(500)).await;
                } else {
                    panic!("unexpected query {query}");
                }
                (
                    axum::http::StatusCode::OK,
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    route_body(Some(target("m768", 768)), None, 1),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = EmbeddingRouterClient::new(
        EmbeddingRouterConfig::new(format!("http://{addr}"), Some(TOKEN.to_owned()))
            .with_cache_ttl(Duration::ZERO)
            .with_timeout(Duration::from_millis(600))
            .with_max_in_flight_lookups(1),
    )
    .expect("router");

    let task_holder = tokio::spawn({
        let client = client.clone();
        async move { client.route(&holder_owner).await }
    });
    tokio::time::timeout(Duration::from_secs(5), holder_entered.notified())
        .await
        .expect("holder_owner holds slot 1");

    let task_queued = tokio::spawn({
        let client = client.clone();
        async move { client.route(&queued_owner).await }
    });
    tokio::time::sleep(Duration::from_millis(250)).await;
    release_holder.notify_waiters();

    assert!(task_holder.await.expect("holder").is_ok());
    let queued_result = task_queued.await.expect("queued");
    assert!(
        queued_result.is_err(),
        "queued lookup must time out under the single shared deadline instead of starting a fresh HTTP timeout"
    );
    server.abort();
}

/// Invalidating an owner whose HTTP lookup is already admitted (stalled at the
/// gateway) immediately wakes waiting callers and frees the gateway slot for
/// the retry, while keeping one shared timeout deadline across retries.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn invalidation_wakes_admitted_waiter_and_keeps_one_timeout_across_retries() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    let calls = Arc::new(AtomicUsize::new(0));
    let first_entered = Arc::new(Notify::new());
    let third_entered = Arc::new(Notify::new());
    let calls_h = Arc::clone(&calls);
    let first_h = Arc::clone(&first_entered);
    let third_h = Arc::clone(&third_entered);

    let app = axum::Router::new().route(
        "/embeddings/route",
        axum::routing::get(move || {
            let calls = Arc::clone(&calls_h);
            let first = Arc::clone(&first_h);
            let third = Arc::clone(&third_h);
            async move {
                let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                match n {
                    1 => {
                        // Stalled old request: never responds on its own.
                        first.notify_waiters();
                        std::future::pending::<()>().await;
                        unreachable!()
                    }
                    2 => (
                        axum::http::StatusCode::OK,
                        [(axum::http::header::CONTENT_TYPE, "application/json")],
                        route_body(Some(target("m1024", 1024)), None, 2),
                    ),
                    3 => {
                        // Second scenario: stalled first attempt before invalidation.
                        third.notify_waiters();
                        std::future::pending::<()>().await;
                        unreachable!()
                    }
                    _ => {
                        // Retry takes 500ms (< 600ms alone), exceeding remaining
                        // budget after the 250ms first attempt.
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        (
                            axum::http::StatusCode::OK,
                            [(axum::http::header::CONTENT_TYPE, "application/json")],
                            route_body(Some(target("m1024", 1024)), None, 3),
                        )
                    }
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    // max_in_flight_lookups = 1 also proves the superseded admitted request
    // releases its slot immediately so the retry is not blocked behind it.
    let client = EmbeddingRouterClient::new(
        EmbeddingRouterConfig::new(format!("http://{addr}"), Some(TOKEN.to_owned()))
            .with_cache_ttl(Duration::ZERO)
            .with_timeout(Duration::from_millis(600))
            .with_max_in_flight_lookups(1),
    )
    .expect("router");
    let owner = owner();

    // Part A: invalidating a stalled admitted lookup wakes the waiter immediately
    // and succeeds with the new route well before the 600ms timeout.
    let task_a = tokio::spawn({
        let client = client.clone();
        async move { client.route(&owner).await }
    });
    tokio::time::timeout(Duration::from_secs(5), first_entered.notified())
        .await
        .expect("call 1 reached gateway");
    client.invalidate_owner(&owner);
    let route = tokio::time::timeout(Duration::from_secs(5), task_a)
        .await
        .expect("retry completes promptly")
        .expect("join")
        .expect("retry succeeds with fresh route");
    assert_eq!(
        route.current_client().expect("current").space().model_id(),
        "m1024"
    );

    // Part B: spending 250ms on attempt 1 + invalidating + 500ms on attempt 2
    // must time out under the single 600ms deadline.
    let task_b = tokio::spawn({
        let client = client.clone();
        async move { client.route(&owner).await }
    });
    tokio::time::timeout(Duration::from_secs(5), third_entered.notified())
        .await
        .expect("call 3 reached gateway");
    tokio::time::sleep(Duration::from_millis(250)).await;
    client.invalidate_owner(&owner);
    let result_b = task_b.await.expect("join b");
    assert!(
        result_b.is_err(),
        "invalidation retry must share one lookup timeout rather than getting a fresh 600ms budget"
    );
    server.abort();
}

/// `max_in_flight_lookups` validates both lower (0) and upper
/// (`tokio::sync::Semaphore::MAX_PERMITS`) bounds, returning `Config` error
/// instead of panicking inside Tokio.
#[test]
fn max_in_flight_lookups_validates_semaphore_bounds() {
    for invalid in [0, tokio::sync::Semaphore::MAX_PERMITS + 1, usize::MAX] {
        let err = EmbeddingRouterClient::new(
            EmbeddingRouterConfig::new("http://127.0.0.1:9999", Some(TOKEN.to_owned()))
                .with_max_in_flight_lookups(invalid),
        )
        .expect_err("out-of-range max_in_flight_lookups must return Config error");
        assert!(
            matches!(err, proxiima::ProxiimaError::Config(_)),
            "expected Config error for {invalid}, got {err:?}"
        );
    }
}

/// `timeout` validates both lower (zero) and upper (`MAX_EMBED_REQUEST_TIMEOUT`,
/// preventing `Instant::now() + timeout` overflow panics such as `Duration::MAX`).
#[test]
fn timeout_validates_bounds_without_panicking() {
    for invalid in [
        Duration::ZERO,
        proxiima_core::embedding::MAX_EMBED_REQUEST_TIMEOUT + Duration::from_secs(1),
        Duration::MAX,
    ] {
        let err = EmbeddingRouterClient::new(
            EmbeddingRouterConfig::new("http://127.0.0.1:9999", Some(TOKEN.to_owned()))
                .with_timeout(invalid),
        )
        .expect_err("out-of-range timeout must return Config error");
        assert!(
            matches!(err, proxiima::ProxiimaError::Config(_)),
            "expected Config error for {invalid:?}, got {err:?}"
        );
    }
}

/// When all HTTP gateway slots and queued distinct-owner slots are occupied,
/// additional distinct-owner misses fail immediately before spawning tasks or
/// growing `fetching`, while concurrent callers for already-active or
/// already-queued owners still coalesce cleanly.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn overload_rejects_excess_distinct_owners_before_spawning_while_preserving_coalescing() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    let active = Arc::new(AtomicUsize::new(0));
    let total_requests = Arc::new(AtomicUsize::new(0));
    let two_in_flight = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());

    let active_h = Arc::clone(&active);
    let total_h = Arc::clone(&total_requests);
    let two_h = Arc::clone(&two_in_flight);
    let release_h = Arc::clone(&release);

    let app = axum::Router::new().route(
        "/embeddings/route",
        axum::routing::get(move || {
            let active = Arc::clone(&active_h);
            let total = Arc::clone(&total_h);
            let two = Arc::clone(&two_h);
            let release = Arc::clone(&release_h);
            async move {
                total.fetch_add(1, Ordering::SeqCst);
                let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                if cur == 2 {
                    two.notify_waiters();
                }
                release.notified().await;
                active.fetch_sub(1, Ordering::SeqCst);
                (
                    axum::http::StatusCode::OK,
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    route_body(Some(target("m768", 768)), None, 1),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    // max_in_flight_lookups = 2 -> 2 active HTTP slots + 2 queued distinct
    // owners = 4 pending distinct owners max.
    let client = EmbeddingRouterClient::new(
        EmbeddingRouterConfig::new(format!("http://{addr}"), Some(TOKEN.to_owned()))
            .with_cache_ttl(LONG)
            .with_timeout(Duration::from_secs(10))
            .with_max_in_flight_lookups(2),
    )
    .expect("router");

    let active_a = owner();
    let active_b = owner();
    let queued_c = owner();
    let queued_d = owner();
    let overflow_e = owner();
    let overflow_f = owner();

    let task_a = tokio::spawn({
        let client = client.clone();
        async move { client.route(&active_a).await }
    });
    let task_b = tokio::spawn({
        let client = client.clone();
        async move { client.route(&active_b).await }
    });
    tokio::time::timeout(Duration::from_secs(5), two_in_flight.notified())
        .await
        .expect("both HTTP slots are held");

    // Fill the 2 queued distinct-owner slots.
    let task_c = tokio::spawn({
        let client = client.clone();
        async move { client.route(&queued_c).await }
    });
    let task_d = tokio::spawn({
        let client = client.clone();
        async move { client.route(&queued_d).await }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(total_requests.load(Ordering::SeqCst), 2);

    // Excess distinct owners must be rejected immediately (well below the 10s
    // timeout) without queuing or hitting the gateway.
    for excess in [overflow_e, overflow_f] {
        let started = tokio::time::Instant::now();
        let err = tokio::time::timeout(Duration::from_secs(1), client.route(&excess))
            .await
            .expect("overload rejection must be immediate")
            .expect_err("excess distinct owner must fail when lookup queue is full");
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "overload must reject immediately, elapsed {:?}",
            started.elapsed()
        );
        assert!(
            err.to_string().contains("lookup queue is full"),
            "unexpected error: {err}"
        );
    }
    assert_eq!(
        total_requests.load(Ordering::SeqCst),
        2,
        "rejected distinct owners must never reach the gateway"
    );

    // Existing active and queued owners MUST still coalesce even while the
    // distinct-owner lookup queue is at capacity.
    let active_coalesced = tokio::spawn({
        let client = client.clone();
        async move { client.route(&active_a).await }
    });
    let queued_coalesced = tokio::spawn({
        let client = client.clone();
        async move { client.route(&queued_c).await }
    });

    // Release active wave, then queued wave.
    release.notify_waiters();
    tokio::time::sleep(Duration::from_millis(50)).await;
    release.notify_waiters();

    assert!(task_a.await.expect("a").is_ok());
    assert!(active_coalesced.await.expect("a dup").is_ok());
    assert!(task_b.await.expect("b").is_ok());
    assert!(task_c.await.expect("c").is_ok());
    assert!(queued_coalesced.await.expect("c dup").is_ok());
    assert!(task_d.await.expect("d").is_ok());
    assert_eq!(
        total_requests.load(Ordering::SeqCst),
        4,
        "exactly 4 gateway calls across active_a, active_b, queued_c, queued_d"
    );

    // Once slots drain, a previously rejected distinct owner succeeds cleanly.
    let task_e = tokio::spawn({
        let client = client.clone();
        async move { client.route(&overflow_e).await }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    release.notify_waiters();
    assert!(
        tokio::time::timeout(Duration::from_secs(2), task_e)
            .await
            .expect("e settles")
            .expect("e join")
            .is_ok()
    );
    server.abort();
}

/// Overlapping `route_fresh` callers for the same Owner must coalesce onto the
/// in-flight authoritative GET instead of cancelling each other and exhausting
/// `ROUTE_LOOKUP_ATTEMPTS`, while explicit `invalidate_owner` still supersedes
/// an in-flight authoritative GET and a subsequent `route_fresh` after
/// completion issues a new GET.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn overlapping_fresh_lookups_coalesce_without_cancelling_each_other() {
    use proxiima_core::embedding::EmbeddingRouter as _;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    let owner = owner();
    let requests = Arc::new(AtomicUsize::new(0));
    let rev = Arc::new(AtomicU64::new(1));
    let first_entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let hold_requests = Arc::new(std::sync::atomic::AtomicBool::new(true));

    let req_c = Arc::clone(&requests);
    let revision_c = Arc::clone(&rev);
    let entered_c = Arc::clone(&first_entered);
    let release_c = Arc::clone(&release);
    let hold_c = Arc::clone(&hold_requests);
    let app = axum::Router::new().route(
        "/embeddings/route",
        axum::routing::get(move || {
            let req_c = Arc::clone(&req_c);
            let revision_c = Arc::clone(&revision_c);
            let entered_c = Arc::clone(&entered_c);
            let release_c = Arc::clone(&release_c);
            let hold_c = Arc::clone(&hold_c);
            async move {
                let n = req_c.fetch_add(1, Ordering::SeqCst) + 1;
                let notified = release_c.notified();
                tokio::pin!(notified);
                if hold_c.load(Ordering::SeqCst) {
                    if n == 1 {
                        entered_c.notify_one();
                    }
                    notified.await;
                }
                let revision = revision_c.load(Ordering::SeqCst);
                let body = serde_json::json!({
                    "current": { "model_id": format!("fresh-m-{revision}"), "dim": 768 },
                    "next": null,
                    "revision": revision,
                });
                (
                    axum::http::StatusCode::OK,
                    [("content-type", "application/json")],
                    body.to_string(),
                )
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = Arc::new(
        EmbeddingRouterClient::new(
            EmbeddingRouterConfig::new(format!("http://{addr}"), None)
                .with_cache_ttl(Duration::from_secs(60))
                .with_timeout(Duration::from_secs(5)),
        )
        .expect("client"),
    );

    // Start the first authoritative `route_fresh` and hold it at the gateway.
    let first = tokio::spawn({
        let client = Arc::clone(&client);
        async move { client.route_fresh(&owner).await }
    });
    tokio::time::timeout(Duration::from_secs(5), first_entered.notified())
        .await
        .expect("first authoritative GET reached gateway");

    // Start five more overlapping `route_fresh` callers while the first GET is
    // still held. Previously each caller cancelled the previous lookup, causing
    // the first caller to exhaust `ROUTE_LOOKUP_ATTEMPTS` (4).
    let mut extras = Vec::new();
    for _ in 0..5 {
        let client = Arc::clone(&client);
        extras.push(tokio::spawn(
            async move { client.route_fresh(&owner).await },
        ));
        tokio::task::yield_now().await;
    }
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "overlapping route_fresh callers must coalesce onto the single in-flight authoritative GET"
    );

    // Release the single held GET: all 6 callers succeed with rev 1.
    release.notify_waiters();
    let first_route = first.await.expect("first join").expect("first ok");
    assert_eq!(
        first_route
            .current_client()
            .expect("current")
            .space()
            .model_id(),
        "fresh-m-1"
    );
    for extra in extras {
        let route = extra.await.expect("extra join").expect("extra ok");
        assert_eq!(
            route.current_client().expect("current").space().model_id(),
            "fresh-m-1"
        );
    }

    // A subsequent `route_fresh` after completion bypasses the 60s cache and
    // fetches rev 2 from the gateway.
    rev.store(2, Ordering::SeqCst);
    hold_requests.store(false, Ordering::SeqCst);
    let refreshed = client.route_fresh(&owner).await.expect("second fresh ok");
    assert_eq!(
        refreshed
            .current_client()
            .expect("current")
            .space()
            .model_id(),
        "fresh-m-2"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 2);

    server.abort();
}

/// Malformed gateway JSON errors report only the Serde category and line/column
/// location and never copy response values into the returned error message or
/// engine warning logs.
#[tokio::test]
async fn malformed_gateway_json_omits_response_values_from_error() {
    use proxiima_core::embedding::EmbeddingRouter as _;

    let sentinel = "SENSITIVE_GATEWAY_SENTINEL_VALUE_987654";
    let body = format!(r#"{{"current":null,"next":null,"revision":"{sentinel}"}}"#);
    let app = axum::Router::new().route(
        "/embeddings/route",
        axum::routing::get(move || {
            let body = body.clone();
            async move {
                (
                    axum::http::StatusCode::OK,
                    [("content-type", "application/json")],
                    body,
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let client =
        EmbeddingRouterClient::new(EmbeddingRouterConfig::new(format!("http://{addr}"), None))
            .expect("client");
    let err = client
        .route(&owner())
        .await
        .expect_err("string revision must fail JSON decoding");
    let msg = err.to_string();
    assert!(
        msg.contains("malformed JSON answer (data at line 1, column "),
        "unexpected error message: {msg}"
    );
    assert!(
        !msg.contains(sentinel),
        "error message must not echo gateway response values: {msg}"
    );
    server.abort();
}

/// An invalid `query_instruction` (missing `{query}`) returned in valid gateway
/// JSON is rejected with a fixed error message so the raw template text never
/// enters logs or persisted `embedding_jobs.last_error`.
#[tokio::test]
async fn invalid_gateway_query_instruction_omits_template_from_error() {
    use proxiima_core::embedding::EmbeddingRouter as _;

    let sentinel = "PRIVATE_QUERY_INSTRUCTION_SENTINEL_12345";
    let body = serde_json::json!({
        "current": {
            "model_id": "m768",
            "dim": 768,
            "query_instruction": sentinel,
        },
        "next": null,
        "revision": 1,
    })
    .to_string();
    let app = axum::Router::new().route(
        "/embeddings/route",
        axum::routing::get(move || {
            let body = body.clone();
            async move {
                (
                    axum::http::StatusCode::OK,
                    [("content-type", "application/json")],
                    body,
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let client =
        EmbeddingRouterClient::new(EmbeddingRouterConfig::new(format!("http://{addr}"), None))
            .expect("client");
    let err = client
        .route(&owner())
        .await
        .expect_err("query_instruction without {query} placeholder must fail");
    let msg = err.to_string();
    assert!(
        msg.contains("must contain the {query} placeholder"),
        "unexpected error message: {msg}"
    );
    assert!(
        !msg.contains(sentinel),
        "error message must not echo raw query_instruction text: {msg}"
    );
    server.abort();
}

/// Every embed call names the revision of the route that chose its model, and
/// a client of a newer revision names the newer one.
#[tokio::test]
async fn an_embed_call_names_its_route_revision() {
    let running = Running::start().await;
    let client = running.client(LONG);
    let owner = owner();
    running
        .gateway
        .answer(200, route_body(Some(target("m768", 768)), None, 7));
    let at_seven = client.route(&owner).await.expect("revision 7");
    let seven = at_seven.current_client().expect("current");
    seven.embed("text at seven").await.expect("an embed call");
    let sent = running.gateway.embeds().pop().expect("the call");
    assert_eq!(sent.revision.as_deref(), Some("7"));
    assert_eq!(sent.owner, Some(owner.into_inner().to_string()));

    running.gateway.answer(
        200,
        route_body(Some(target("m768", 768)), Some(target("m1024", 1024)), 8),
    );
    client.invalidate_owner(&owner);
    let at_eight = client.route(&owner).await.expect("revision 8");
    at_eight
        .current_client()
        .expect("current")
        .embed("text at eight")
        .await
        .expect("an embed call");
    let sent = running.gateway.embeds().pop().expect("the call");
    assert_eq!(
        sent.revision.as_deref(),
        Some("8"),
        "the same target at a newer revision names the newer revision"
    );
}

/// The gateway refuses an embed call of `owner`'s cached route at revision
/// 7 with `status`, after it published revision 8: the refusal is
/// retryable, and the next lookup asks the gateway and answers revision 8.
async fn refuse_seven_after_eight(
    running: &Running,
    client: &EmbeddingRouterClient,
    owner: OwnerId,
    status: u16,
) -> proxiima::embedding::BoundEmbeddingClient {
    use proxiima::embedding::LlmError;

    running
        .gateway
        .answer(200, route_body(Some(target("m768", 768)), None, 7));
    let seven = client
        .route(&owner)
        .await
        .expect("revision 7")
        .current_client()
        .expect("current")
        .clone();
    running.gateway.answer(
        200,
        route_body(Some(target("m768", 768)), Some(target("m1024", 1024)), 8),
    );
    *running.gateway.refuse_embeds.lock().expect("gateway lock") =
        Some((status, None, "route revision 7 is stale".to_owned()));
    let refused = seven
        .embed("text routed at seven")
        .await
        .expect_err("the gateway refuses a stale revision");
    *running.gateway.refuse_embeds.lock().expect("gateway lock") = None;
    assert!(
        matches!(refused, LlmError::Retryable { status: Some(answered), .. } if answered == status),
        "{status}: {refused:?}"
    );
    assert_eq!(
        running
            .gateway
            .embeds()
            .pop()
            .expect("the call")
            .revision
            .as_deref(),
        Some("7")
    );
    let routed = client
        .route(&owner)
        .await
        .expect("a lookup after the refusal");
    assert_eq!(
        routed.revision(),
        Some(8),
        "{status}: the refused revision is not served from the cache"
    );
    seven
}

/// A gateway refusing a call routed before the Owner's current revision with
/// `409 Conflict` or `412 Precondition Failed` supersedes that revision in
/// the cache: the caller routes again, and gets the newer revision without
/// waiting for the cache to expire.
#[tokio::test]
async fn a_stale_revision_refusal_routes_the_next_lookup_to_the_gateway() {
    let running = Running::start().await;
    let client = running.client(LONG);
    for status in [409_u16, 412] {
        refuse_seven_after_eight(&running, &client, owner(), status).await;
    }
}

/// A refusal of revision 7 that arrives once revision 8 is cached leaves 8
/// cached, and the superseded 7 still refuses a gateway answering below it.
#[tokio::test]
async fn a_late_stale_revision_refusal_keeps_the_newer_route_and_its_floor() {
    let running = Running::start().await;
    let client = running.client(LONG);
    let owner = owner();
    let seven = refuse_seven_after_eight(&running, &client, owner, 409).await;

    for status in [409_u16, 412] {
        *running.gateway.refuse_embeds.lock().expect("gateway lock") =
            Some((status, None, "route revision 7 is stale".to_owned()));
        seven
            .embed("a late call routed at seven")
            .await
            .expect_err("the gateway refuses a stale revision");
        let lookups = running.gateway.routes().len();
        let routed = client.route(&owner).await.expect("the cached route");
        assert_eq!(routed.revision(), Some(8), "{status}");
        assert_eq!(
            running.gateway.routes().len(),
            lookups,
            "{status}: revision 8 is served from the cache"
        );
    }
}

/// A refusal supersedes revision 7 without lowering the floor it set: a
/// gateway that then answers revision 6 is refused as stale.
#[tokio::test]
async fn a_superseded_revision_still_refuses_an_older_answer() {
    let running = Running::start().await;
    let client = running.client(LONG);
    let owner = owner();
    running
        .gateway
        .answer(200, route_body(Some(target("m768", 768)), None, 7));
    let seven = client
        .route(&owner)
        .await
        .expect("revision 7")
        .current_client()
        .expect("current")
        .clone();
    *running.gateway.refuse_embeds.lock().expect("gateway lock") =
        Some((412, None, "route revision 7 is stale".to_owned()));
    seven
        .embed("text routed at seven")
        .await
        .expect_err("the gateway refuses a stale revision");
    running
        .gateway
        .answer(200, route_body(Some(target("m768", 768)), None, 6));
    let lookups = running.gateway.routes().len();
    let refused = client
        .route(&owner)
        .await
        .expect_err("a gateway answering below the superseded revision");
    assert_eq!(
        running.gateway.routes().len(),
        lookups + 1,
        "the superseded revision is not served from the cache"
    );
    assert!(refused.stale().is_some(), "{refused}");
}

/// A refusal of revision 7 by the embed gateway outlasts a lagging route
/// replica: a lookup that answers revision 7 again, with the same targets,
/// is refused as stale and leaves 7 refused, and only revision 8 is served.
#[tokio::test]
async fn a_refused_revision_is_not_served_again_by_a_lagging_replica() {
    let running = Running::start().await;
    let client = running.client(LONG);
    for status in [409_u16, 412] {
        let owner = owner();
        running
            .gateway
            .answer(200, route_body(Some(target("m768", 768)), None, 7));
        let seven = client
            .route(&owner)
            .await
            .expect("revision 7")
            .current_client()
            .expect("current")
            .clone();
        *running.gateway.refuse_embeds.lock().expect("gateway lock") =
            Some((status, None, "route revision 7 is stale".to_owned()));
        seven
            .embed("text routed at seven")
            .await
            .expect_err("the gateway refuses a stale revision");
        *running.gateway.refuse_embeds.lock().expect("gateway lock") = None;

        for _ in 0..2 {
            let refused = client
                .route(&owner)
                .await
                .expect_err("a replica answering the refused revision");
            assert_eq!(
                refused.stale(),
                Some(proxiima::embedding::StaleRouteRevision {
                    received: 7,
                    required: 7,
                }),
                "{status}: {refused}"
            );
        }
        running.gateway.answer(
            200,
            route_body(Some(target("m768", 768)), Some(target("m1024", 1024)), 8),
        );
        let routed = client.route(&owner).await.expect("revision 8");
        assert_eq!(routed.revision(), Some(8), "{status}");
        let lookups = running.gateway.routes().len();
        client.route(&owner).await.expect("the cached route");
        assert_eq!(
            running.gateway.routes().len(),
            lookups,
            "{status}: revision 8 is served from the cache"
        );
    }
}

/// A gateway error that echoes the submitted text never reaches an error
/// message: a failed status keeps its code, `Retry-After` and
/// classification, and a malformed success says only where its JSON broke.
#[tokio::test]
async fn an_embed_error_never_carries_the_gateways_body() {
    use proxiima::embedding::{EmbeddingConfigurationFault, LlmError};

    const CANARY: &str = "PRIVATE_MEMORY_CANARY_TEXT";
    let running = Running::start().await;
    let client = running.client(LONG);
    let owner = owner();
    running
        .gateway
        .answer(200, route_body(Some(target("m768", 768)), None, 1));
    let route = client.route(&owner).await.expect("route");
    let bound = route.current_client().expect("current");
    let refuse = |status: u16, retry_after: Option<&'static str>, body: String| {
        *running.gateway.refuse_embeds.lock().expect("gateway lock") =
            Some((status, retry_after, body));
    };
    let assert_redacted = |err: &LlmError| {
        assert!(!err.to_string().contains(CANARY), "{err}");
        assert!(!format!("{err:?}").contains(CANARY), "{err:?}");
    };

    refuse(
        500,
        Some("7"),
        format!("upstream failed on input: {CANARY}"),
    );
    let err = bound.embed(CANARY).await.expect_err("HTTP 500");
    assert!(
        matches!(
            err,
            LlmError::Retryable { status: Some(500), retry_after: Some(delay), .. }
                if delay == Duration::from_secs(7)
        ),
        "{err:?}"
    );
    assert_redacted(&err);

    refuse(400, None, format!("{{\"error\":\"bad input: {CANARY}\"}}"));
    let err = bound.embed(CANARY).await.expect_err("HTTP 400 on index");
    assert!(
        matches!(
            err,
            LlmError::Configuration(EmbeddingConfigurationFault::BadRequest)
        ),
        "the sentinel probe is refused too: {err:?}"
    );
    assert_redacted(&err);
    let err = bound
        .embed_query(CANARY, QueryTask::DEFAULT)
        .await
        .expect_err("HTTP 400 on search");
    assert!(
        matches!(
            err,
            LlmError::Retryable {
                status: Some(400),
                ..
            }
        ),
        "{err:?}"
    );
    assert_redacted(&err);

    refuse(200, None, format!("{{\"data\": [\"{CANARY}\""));
    let err = bound.embed(CANARY).await.expect_err("malformed JSON");
    assert!(
        matches!(
            err,
            LlmError::Retryable {
                status: Some(200),
                ..
            }
        ),
        "{err:?}"
    );
    assert!(err.to_string().contains("line 1"), "{err}");
    assert_redacted(&err);
}

/// A client that saw revision 8 for an Owner and then meets a replica
/// serving revision 7 refuses the answer with both revisions, and every
/// revision-guarded cutover operation answers that refusal as
/// `RouteRevisionStale`, the retryable refusal of a lagging route, instead of
/// an outage or an internal fault.
#[tokio::test]
async fn a_lagging_replica_after_a_newer_revision_is_a_stale_route_for_every_cutover_step() {
    use proxiima_core::{EmbeddingReconcileScope, StorageError};

    let running = Running::start().await;
    // Every answer expires at once, so each lookup asks the gateway.
    let client = running.client(Duration::ZERO);
    let owner = owner();
    running
        .gateway
        .answer(200, route_body(Some(target("m1024", 1024)), None, 8));
    client.route(&owner).await.expect("revision 8");
    running
        .gateway
        .answer(200, route_body(Some(target("m768", 768)), None, 7));
    let refused = client
        .route_fresh(&owner)
        .await
        .map(|_| ())
        .expect_err("revision 7 after revision 8");
    assert_eq!(
        refused.stale(),
        Some(proxiima_core::embedding::StaleRouteRevision {
            received: 7,
            required: 8,
        })
    );

    let engine = proxiima_core::Engine::new_or_panic_for_tests(
        proxiima_core::SpiiceRegistry::new()
            .try_freeze()
            .expect("freeze"),
        proxiima_core::StoragePorts::rejecting_for_tests(),
    )
    .with_embedding_router(Arc::new(client));
    let stale = |step: &str, result: Result<(), StorageError>| {
        assert!(
            matches!(result, Err(StorageError::RouteRevisionStale(_))),
            "{step}: {result:?}"
        );
    };
    stale(
        "fence",
        engine
            .fence_embedding_writes_at_revision(&owner, 7)
            .await
            .map(|_| ()),
    );
    stale(
        "reconcile",
        engine
            .reconcile_embeddings_for_owner_at_revision(
                &owner,
                EmbeddingReconcileScope::MissingOnly,
                None,
                7,
            )
            .await
            .map(|_| ()),
    );
    stale(
        "coverage",
        engine
            .embedding_coverage_at_revision(&owner, 7)
            .await
            .map(|_| ()),
    );
    stale(
        "purge",
        engine
            .purge_embedding_spaces_at_revision(&owner, 7)
            .await
            .map(|_| ()),
    );
}
