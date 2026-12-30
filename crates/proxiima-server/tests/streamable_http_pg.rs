use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

mod common;

use async_trait::async_trait;
use common::{create_db, initialize, initialized, split_role_urls};
use proxiima_core::{
    AuthError, AuthPath, Authenticator, AuthzContext, Credentials, OwnerId, RevalidationConfig,
    Role, SpiiceRegistry, UserId,
};
use proxiima_server::EdgeAuth;
use serde_json::json;
use tokio::task::JoinHandle;

#[tokio::test]
async fn missing_auth_returns_401() -> Result<(), Box<dyn std::error::Error>> {
    let (handle, addr, db_name) = common::start_server(Arc::new(EdgeAuth::headless())).await?;

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/mcp"))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
        .send()
        .await?;
    assert_eq!(response.status().as_u16(), 401);

    common::stop_server(handle, &db_name).await?;
    Ok(())
}

#[tokio::test]
async fn allowed_browser_preflight_skips_bearer_auth() -> Result<(), Box<dyn std::error::Error>> {
    let (handle, addr, db_name) = common::start_server(Arc::new(EdgeAuth::headless())).await?;

    let response = reqwest::Client::new()
        .request(reqwest::Method::OPTIONS, format!("http://{addr}/mcp"))
        .header("Origin", "http://localhost:5173")
        .header("Access-Control-Request-Method", "POST")
        .header(
            "Access-Control-Request-Headers",
            "authorization,content-type,x-proxiima-owner",
        )
        .send()
        .await?;
    assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);
    assert_eq!(
        response
            .headers()
            .get("Access-Control-Allow-Origin")
            .and_then(|value| value.to_str().ok()),
        Some("http://localhost:5173")
    );
    assert_eq!(
        response
            .headers()
            .get("Access-Control-Allow-Headers")
            .and_then(|value| value.to_str().ok()),
        Some("authorization,content-type,x-proxiima-owner")
    );

    common::stop_server(handle, &db_name).await?;
    Ok(())
}

#[tokio::test]
async fn disallowed_origin_returns_403_with_valid_token() -> Result<(), Box<dyn std::error::Error>>
{
    let auth_store = Arc::new(
        EdgeAuth::headless().with_host(Arc::new(TestHostAuth::new(common::nil_owner(), None))),
    );
    let (handle, addr, db_name) = common::start_server(auth_store).await?;

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/mcp"))
        .header("Origin", "https://example.invalid")
        .header("Authorization", "Bearer host-token")
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
        .send()
        .await?;
    assert_eq!(response.status().as_u16(), 403);

    common::stop_server(handle, &db_name).await?;
    Ok(())
}

fn check_utterance_contract(tools: &[serde_json::Value]) {
    let get = |name| {
        tools
            .iter()
            .find(|t| t["name"] == name)
            .expect("advertised tool")
    };
    let single = &get("core_record_utterance")["inputSchema"];
    let batch = get("core_record_utterance_batch");
    let input = &batch["inputSchema"];
    let turns = &input["properties"]["turns"];
    let item = &turns["items"];
    assert_eq!(input["required"], json!(["turns"]));
    assert!(input["properties"]["space"].is_object());
    assert_eq!(turns["minItems"], 1);
    assert_eq!(
        turns["maxItems"],
        proxiima_core::ledger!(Proxiima.Admission.utteranceBatchMax)
    );
    assert_eq!(
        turns["x-proxiima-max-bytes"],
        proxiima_core::ledger!(Proxiima.Admission.utteranceBatchBytes)
    );
    assert_eq!(item["additionalProperties"], false);
    assert!(item["properties"].get("space").is_none());
    for (field, max) in [
        ("text", 20_000),
        ("idempotency_key", proxiima_core::IdempotencyKey::MAX_CHARS),
    ] {
        assert_eq!(single["properties"][field]["maxLength"], max, "{single}");
        assert_eq!(item["properties"][field]["maxLength"], max, "{item}");
    }
    let key = json!("idempotency_key");
    assert!(!single["required"].as_array().unwrap().contains(&key));
    assert!(item["required"].as_array().unwrap().contains(&key));
    assert_eq!(batch["annotations"]["idempotentHint"], true, "{batch}");
}

#[tokio::test]
async fn host_bearer_lists_all_tools_without_origin() -> Result<(), Box<dyn std::error::Error>> {
    let auth_store = Arc::new(
        EdgeAuth::headless().with_host(Arc::new(TestHostAuth::new(common::nil_owner(), None))),
    );
    let (handle, addr, db_name) = common::start_server(auth_store).await?;

    let client = reqwest::Client::new();
    let url = format!("http://{addr}/mcp");
    let bearer = "Bearer host-token";
    let session_id = initialize_without_origin(&client, &url, bearer).await?;
    initialized_without_origin(&client, &url, &session_id, bearer).await?;
    let list = post_rpc_without_origin(
        &client,
        &url,
        Some(&session_id),
        bearer,
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
    )
    .await?;
    check_utterance_contract(list["result"]["tools"].as_array().expect("tools"));
    let names: Vec<_> = list["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert!(names.contains(&"core_remember"));
    assert!(!names.contains(&"core_get_memory"));
    assert!(!names.contains(&"core_walk_memory_lineage"));
    let search = list["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .find(|tool| tool["name"] == "core_search_memories")
        .expect("search tool");
    assert!(
        search["inputSchema"]["properties"]["time_basis"].is_object(),
        "{search}"
    );
    assert!(names.contains(&"core_fact"));

    let resources = post_rpc_without_origin(
        &client,
        &url,
        Some(&session_id),
        bearer,
        json!({"jsonrpc": "2.0", "id": 3, "method": "resources/list", "params": {}}),
    )
    .await?;
    let resource_uris: Vec<_> = resources["result"]["resources"]
        .as_array()
        .expect("resources")
        .iter()
        .filter_map(|resource| resource["uri"].as_str())
        .collect();
    assert!(
        resource_uris.contains(&"proxiima://tools"),
        "got {resource_uris:?}"
    );

    let templates = post_rpc_without_origin(
        &client,
        &url,
        Some(&session_id),
        bearer,
        json!({"jsonrpc": "2.0", "id": 4, "method": "resources/templates/list", "params": {}}),
    )
    .await?;
    let template_items = templates["result"]
        .get("resourceTemplates")
        .or_else(|| templates["result"].get("resource_templates"))
        .and_then(serde_json::Value::as_array)
        .expect("resource templates");
    let template_uris: Vec<_> = template_items
        .iter()
        .filter_map(|template| {
            template
                .get("uriTemplate")
                .or_else(|| template.get("uri_template"))
                .and_then(serde_json::Value::as_str)
        })
        .collect();
    assert!(template_uris.contains(&"proxiima://memory/{id}{?neighbor_edges,version,space}"));
    assert!(template_uris.contains(&"proxiima://memories{?ids,version}"));
    assert!(template_uris.contains(&"proxiima://goals{?state,space,limit,cursor,include_text}"));
    assert!(
        template_uris.contains(&"proxiima://goal/{id}/surroundings{?depth,limit,cursor,version}")
    );
    assert!(template_uris.contains(&"proxiima://memory/{id}/impact{?depth,limit,cursor}"));
    assert!(
        template_uris
            .contains(&"proxiima://memory/{id}/lineage{?direction,depth,limit,cursor,edges}")
    );
    assert!(
        !template_uris
            .iter()
            .any(|uri| uri.contains("proxiima://edges")),
        "proxiima://edges is not a resource; catalog is neighbor_edges/lineage: {template_uris:?}"
    );

    common::stop_server(handle, &db_name).await?;
    Ok(())
}

#[tokio::test]
async fn host_bearer_sse_get_closes_at_identity_expiry() -> Result<(), Box<dyn std::error::Error>> {
    let auth = Arc::new(TestHostAuth::new(nil_owner(), Some(Duration::from_secs(2))));
    let (handle, addr, db_name) =
        start_host_auth_server(auth, RevalidationConfig::default()).await?;
    let client = reqwest::Client::new();
    let url = format!("http://{addr}/mcp");
    let bearer = "Bearer host-token";
    let session_id = initialize(&client, &url, bearer).await?;
    initialized(&client, &url, &session_id, bearer).await?;

    let response = open_standalone_sse(&client, &url, &session_id, bearer).await?;
    tokio::time::timeout(Duration::from_secs(10), response.bytes())
        .await
        .expect("SSE stream closes after identity expiry")?;

    common::stop_server(handle, &db_name).await?;
    Ok(())
}

use common::nil_owner;

#[derive(Debug)]
struct TestHostAuth {
    owner: OwnerId,
    subject: Option<UserId>,
    roles: Option<Vec<(OwnerId, Role)>>,
    ttl: Option<Duration>,
}

impl TestHostAuth {
    fn new(owner: OwnerId, ttl: Option<Duration>) -> Self {
        Self {
            owner,
            subject: None,
            roles: None,
            ttl,
        }
    }

    fn with_roles(owner: OwnerId, roles: Vec<(OwnerId, Role)>) -> Self {
        Self {
            owner,
            subject: None,
            roles: Some(roles),
            ttl: None,
        }
    }

    fn with_subject_roles(owner: OwnerId, subject: UserId, roles: Vec<(OwnerId, Role)>) -> Self {
        Self {
            owner,
            subject: Some(subject),
            roles: Some(roles),
            ttl: None,
        }
    }

    fn authz(&self) -> AuthzContext {
        let subject = self.subject.unwrap_or_else(|| self.owner.as_user());
        let authz = self.roles.as_ref().map_or_else(
            || AuthzContext::for_subject(subject, AuthPath::HostBearer),
            |roles| {
                AuthzContext::for_subject_with_role(subject, roles.clone(), AuthPath::HostBearer)
            },
        );
        authz
            .with_default_owner(self.owner)
            .expect("test default owner has a role")
            .with_expires_at(self.ttl.map(|ttl| std::time::SystemTime::now() + ttl))
    }
}

#[async_trait]
impl Authenticator for TestHostAuth {
    async fn authenticate(&self, creds: &Credentials) -> Result<AuthzContext, AuthError> {
        match creds {
            Credentials::Bearer(token) if token == "host-token" => Ok(self.authz()),
            Credentials::Bearer(_) => Err(AuthError::InvalidCredentials),
        }
    }
}

type HostServer = (
    JoinHandle<Result<(), proxiima_server::ServerError>>,
    SocketAddr,
    String,
);

async fn start_host_auth_server(
    authenticator: Arc<TestHostAuth>,
    revalidation: RevalidationConfig,
) -> Result<HostServer, Box<dyn std::error::Error>> {
    let db_name = create_db().await?;
    let (runtime_url, platform_url) = split_role_urls(&db_name).await?;
    let registry = SpiiceRegistry::new();
    let server = common::host_from_database_urls(&runtime_url, &platform_url, registry, 0).await?;
    let auth_store = Arc::new(EdgeAuth::headless().with_host(authenticator));
    let (handle, addr) = common::serve_loopback(server, auth_store, revalidation).await?;
    Ok((handle, addr, db_name))
}

async fn start_host_auth_server_on_db(
    authenticator: Arc<TestHostAuth>,
    db_name: &str,
) -> Result<
    (
        JoinHandle<Result<(), proxiima_server::ServerError>>,
        SocketAddr,
    ),
    Box<dyn std::error::Error>,
> {
    let (runtime_url, platform_url) = split_role_urls(db_name).await?;
    let server =
        common::host_from_database_urls(&runtime_url, &platform_url, SpiiceRegistry::new(), 0)
            .await?;
    let auth_store = Arc::new(EdgeAuth::headless().with_host(authenticator));
    let (handle, addr) =
        common::serve_loopback(server, auth_store, RevalidationConfig::default()).await?;
    Ok((handle, addr))
}

async fn open_standalone_sse(
    client: &reqwest::Client,
    url: &str,
    session_id: &str,
    bearer: &str,
) -> Result<reqwest::Response, Box<dyn std::error::Error>> {
    let response = client
        .get(url)
        .header("Origin", "http://localhost")
        .header("Authorization", bearer)
        .header("X-Proxiima-Owner", common::nil_owner_header())
        .header("MCP-Protocol-Version", "2025-03-26")
        .header("Mcp-Session-Id", session_id)
        .header("Accept", "text/event-stream")
        .send()
        .await?;
    assert!(response.status().is_success(), "{}", response.status());
    Ok(response)
}

async fn initialize_without_origin(
    client: &reqwest::Client,
    url: &str,
    bearer: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let response = client
        .post(url)
        .header("Authorization", bearer)
        .header("X-Proxiima-Owner", common::nil_owner_header())
        .header("MCP-Protocol-Version", "2025-03-26")
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "test", "version": "0"}
            }
        }))
        .send()
        .await?;
    assert!(response.status().is_success(), "{}", response.status());
    let session_id = response
        .headers()
        .get("Mcp-Session-Id")
        .ok_or("missing session id")?
        .to_str()?
        .to_string();
    let _ = common::sse_json(response).await?;
    Ok(session_id)
}

async fn initialized_without_origin(
    client: &reqwest::Client,
    url: &str,
    session_id: &str,
    bearer: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let response = client
        .post(url)
        .header("Authorization", bearer)
        .header("X-Proxiima-Owner", common::nil_owner_header())
        .header("MCP-Protocol-Version", "2025-03-26")
        .header("Mcp-Session-Id", session_id)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .json(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .send()
        .await?;
    assert!(response.status().is_success(), "{}", response.status());
    Ok(())
}

async fn post_rpc_without_origin(
    client: &reqwest::Client,
    url: &str,
    session_id: Option<&str>,
    bearer: &str,
    body: serde_json::Value,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let mut request = client
        .post(url)
        .header("Authorization", bearer)
        .header("X-Proxiima-Owner", common::nil_owner_header())
        .header("MCP-Protocol-Version", "2025-03-26")
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .json(&body);
    if let Some(session_id) = session_id {
        request = request.header("Mcp-Session-Id", session_id);
    }
    let response = request.send().await?;
    assert!(response.status().is_success(), "{}", response.status());
    common::sse_json(response).await
}

async fn initialize_without_owner(
    client: &reqwest::Client,
    url: &str,
    bearer: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let response = client
        .post(url)
        .header("Authorization", bearer)
        .header("MCP-Protocol-Version", "2025-03-26")
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "issue-668", "version": "0"}
            }
        }))
        .send()
        .await?;
    assert!(response.status().is_success(), "{}", response.status());
    let session_id = response
        .headers()
        .get("Mcp-Session-Id")
        .ok_or("missing session id")?
        .to_str()?
        .to_owned();
    let _ = common::sse_json(response).await?;
    Ok(session_id)
}

async fn post_rpc_without_owner(
    client: &reqwest::Client,
    url: &str,
    session_id: &str,
    bearer: &str,
    body: serde_json::Value,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let response = client
        .post(url)
        .header("Authorization", bearer)
        .header("MCP-Protocol-Version", "2025-03-26")
        .header("Mcp-Session-Id", session_id)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .json(&body)
        .send()
        .await?;
    assert!(response.status().is_success(), "{}", response.status());
    common::sse_json(response).await
}

async fn call_tool_raw(
    client: &reqwest::Client,
    url: &str,
    session_id: &str,
    bearer: &str,
    id: u64,
    name: &str,
    arguments: serde_json::Value,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    post_rpc_without_owner(
        client,
        url,
        session_id,
        bearer,
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {"name": name, "arguments": arguments}
        }),
    )
    .await
}

async fn notify_without_owner(
    client: &reqwest::Client,
    url: &str,
    session_id: &str,
    bearer: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let response = client
        .post(url)
        .header("Authorization", bearer)
        .header("MCP-Protocol-Version", "2025-03-26")
        .header("Mcp-Session-Id", session_id)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .json(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .send()
        .await?;
    assert!(response.status().is_success(), "{}", response.status());
    Ok(())
}

async fn read_resource_without_owner(
    client: &reqwest::Client,
    url: &str,
    session_id: &str,
    bearer: &str,
    uri: &str,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    post_rpc_without_owner(
        client,
        url,
        session_id,
        bearer,
        json!({"jsonrpc": "2.0", "id": 71, "method": "resources/read", "params": {"uri": uri}}),
    )
    .await
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "the helper consumes each one-shot JSON-RPC response at the call site"
)]
fn tool_result(value: serde_json::Value) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    if let Some(error) = value.get("error") {
        return Err(format!("tool error: {error}").into());
    }
    if value["result"]["isError"] == true {
        return Err(format!("tool error result: {}", value["result"]).into());
    }
    let content = value["result"]["structuredContent"]
        .as_object()
        .ok_or("tool result missing object structuredContent")?;
    Ok(serde_json::Value::Object(content.clone()))
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "the helper consumes each one-shot JSON-RPC response at the call site"
)]
fn tool_error(value: serde_json::Value) -> String {
    value["error"]["message"]
        .as_str()
        .or_else(|| {
            value["result"]["isError"]
                .as_bool()
                .and_then(|_| value["result"]["content"][0]["text"].as_str())
        })
        .unwrap_or_default()
        .to_owned()
}

/// An id of `memory`'s store that names nothing: its last bit flipped.
fn same_store_absent_id(memory: &str) -> Result<String, uuid::Error> {
    let id = uuid::Uuid::parse_str(memory)?;
    Ok(uuid::Uuid::from_u128(id.as_u128() ^ 1).to_string())
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one HTTP fixture exercises destination selection, all goal actions, lifecycle, and reader isolation"
)]
async fn multi_space_goal_and_memory_lifecycle_uses_one_http_session()
-> Result<(), Box<dyn std::error::Error>> {
    let db_name = create_db().await?;
    let default_owner = OwnerId::from(UserId::new(uuid::Uuid::now_v7()));
    let shared_owner = OwnerId::from(proxiima_core::GroupId::new(uuid::Uuid::now_v7()));
    let auth = Arc::new(TestHostAuth::with_roles(
        default_owner,
        vec![(shared_owner, Role::admin())],
    ));
    let (handle, addr) = start_host_auth_server_on_db(auth, &db_name).await?;
    // The bearer's admin role on the group is stored membership: the
    // lifecycle writes below re-read it at commit.
    let membership_pool = sqlx::PgPool::connect(&proxiima_pg_testkit::db_url(&db_name)).await?;
    proxiima_storage_pg::test_fixtures::add_member(
        &membership_pool,
        proxiima_core::GroupId::new(shared_owner.into_inner()),
        default_owner,
        proxiima_core::Relation::Admin,
    )
    .await?;
    membership_pool.close().await;
    let client = reqwest::Client::new();
    let url = format!("http://{addr}/mcp");
    let bearer = "Bearer host-token";
    let session = initialize_without_owner(&client, &url, bearer)
        .await
        .map_err(|error| format!("initialize without owner: {error}"))?;
    notify_without_owner(&client, &url, &session, bearer)
        .await
        .map_err(|error| format!("initialized notification: {error}"))?;

    let spaces = tool_result(
        call_tool_raw(
            &client,
            &url,
            &session,
            bearer,
            2,
            "core_memory_spaces",
            json!({}),
        )
        .await
        .map_err(|error| format!("memory spaces: {error}"))?,
    )?;
    let shared_key = shared_owner.to_string();
    assert!(
        spaces["spaces"]
            .as_array()
            .is_some_and(|items| items.iter().any(|space| space["key"] == shared_key))
    );

    let private = tool_result(
        call_tool_raw(
            &client,
            &url,
            &session,
            bearer,
            3,
            "core_remember",
            json!({"title": "private evidence", "body": "private evidence body", "idempotency_key": "issue-668-private"}),
        )
        .await
        .map_err(|error| format!("private remember: {error}"))?,
    )?;
    let private_id = private["handle"]
        .as_str()
        .ok_or("private handle")?
        .to_owned();
    let shared_memory = tool_result(
        call_tool_raw(
            &client,
            &url,
            &session,
            bearer,
            31,
            "core_remember",
            json!({"space": shared_key, "title": "shared lifecycle memory", "body": "shared lifecycle body", "idempotency_key": "issue-668-shared-memory"}),
        )
        .await?,
    )?;
    let shared_memory_id = shared_memory["handle"]
        .as_str()
        .ok_or("shared memory handle")?
        .to_owned();
    let perspective = tool_result(
        call_tool_raw(
            &client,
            &url,
            &session,
            bearer,
            32,
            "core_interpret",
            json!({"space": shared_key, "claim": "the shared lifecycle memory is useful evidence", "confidence": 90, "subjects": [shared_memory_id]}),
        )
        .await?,
    )?;
    let perspective_id = perspective["handle"]
        .as_str()
        .ok_or("perspective handle")?
        .to_owned();

    let goal = tool_result(
        call_tool_raw(
            &client,
            &url,
            &session,
            bearer,
            4,
            "core_goal",
            json!({"action": "set", "space": shared_key, "schema_id": "core/simple-text-v1", "title": "shared goal", "text": "shared goal body", "body": {}, "evidence": [private_id], "motivated_by": [perspective_id], "idempotency_key": "issue-668-goal"}),
        )
        .await
        .map_err(|error| format!("goal set: {error}"))?,
    )?;
    let goal_id = goal["handle"].as_str().ok_or("goal handle")?.to_owned();
    let default_goal = tool_result(
        call_tool_raw(
            &client,
            &url,
            &session,
            bearer,
            41,
            "core_goal",
            json!({"action": "set", "schema_id": "core/simple-text-v1", "title": "default goal", "text": "default goal body", "body": {}, "idempotency_key": "issue-668-default-goal"}),
        )
        .await?,
    )?;
    let default_goal_id = default_goal["handle"]
        .as_str()
        .ok_or("default goal handle")?
        .to_owned();

    let missing_reason = call_tool_raw(
        &client,
        &url,
        &session,
        bearer,
        49,
        "core_goal",
        json!({"action": "pause", "space": shared_key, "goal": goal_id, "pending": "keep", "idempotency_key": "issue-668-pause-no-reason"}),
    )
    .await?;
    assert!(
        tool_result(missing_reason).is_err(),
        "pause without reason must be refused"
    );
    let blank_reason = call_tool_raw(
        &client,
        &url,
        &session,
        bearer,
        50,
        "core_goal",
        json!({"action": "pause", "space": shared_key, "goal": goal_id, "pending": "keep", "reason": "   ", "idempotency_key": "issue-668-pause-blank-reason"}),
    )
    .await?;
    assert!(
        tool_result(blank_reason).is_err(),
        "pause with blank reason must be refused"
    );

    let transition = tool_result(
        call_tool_raw(
            &client,
            &url,
            &session,
            bearer,
            5,
            "core_goal",
            json!({"action": "pause", "space": shared_key, "goal": goal_id, "pending": "keep", "reason": "waiting on review", "idempotency_key": "issue-668-pause"}),
        )
        .await?,
    )?;
    assert!(transition["handle"].as_str().is_some());

    let resumed = tool_result(
        call_tool_raw(
            &client,
            &url,
            &session,
            bearer,
            51,
            "core_goal",
            json!({"action": "resume", "space": shared_key, "goal": transition["handle"], "idempotency_key": "issue-668-resume"}),
        )
        .await?,
    )?;
    let modified = tool_result(
        call_tool_raw(
            &client,
            &url,
            &session,
            bearer,
            52,
            "core_goal",
            json!({"action": "modify", "space": shared_key, "goal": resumed["handle"], "schema_id": "core/simple-text-v1", "title": "shared goal revised", "text": "shared goal revised body", "body": {}, "idempotency_key": "issue-668-modify"}),
        )
        .await?,
    )?;
    let achieved = tool_result(
        call_tool_raw(
            &client,
            &url,
            &session,
            bearer,
            53,
            "core_goal",
            json!({"action": "mark_achieved", "space": shared_key, "goal": modified["handle"], "evidence": [private_id], "idempotency_key": "issue-668-achieve"}),
        )
        .await?,
    )?;
    assert!(achieved["handle"].as_str().is_some());
    let parent = tool_result(
        call_tool_raw(
            &client,
            &url,
            &session,
            bearer,
            54,
            "core_goal",
            json!({"action": "set", "space": shared_key, "schema_id": "core/simple-text-v1", "title": "decomposition parent", "text": "decomposition parent body", "body": {}, "idempotency_key": "issue-668-parent"}),
        )
        .await?,
    )?;
    let decomposed = tool_result(
        call_tool_raw(
            &client,
            &url,
            &session,
            bearer,
            55,
            "core_goal",
            json!({"action": "decompose", "space": shared_key, "goal": parent["handle"], "children": [{"schema_id": "core/simple-text-v1", "title": "child one", "text": "child one body", "body": {}}, {"schema_id": "core/simple-text-v1", "title": "child two", "text": "child two body", "body": {}}], "idempotency_key": "issue-668-decompose"}),
        )
        .await?,
    )?;
    assert_eq!(decomposed["children"].as_array().map(Vec::len), Some(2));

    for (id, action, arguments) in [
        (
            61,
            "transition",
            json!({"action": "pause", "space": default_owner.to_string(), "goal": parent["handle"], "pending": "keep", "reason": "waiting on review", "idempotency_key": "issue-668-wrong-transition"}),
        ),
        (
            62,
            "modify",
            json!({"action": "modify", "space": default_owner.to_string(), "goal": parent["handle"], "schema_id": "core/simple-text-v1", "title": "wrong space", "text": "wrong space body", "body": {}, "idempotency_key": "issue-668-wrong-modify"}),
        ),
        (
            63,
            "mark_achieved",
            json!({"action": "mark_achieved", "space": default_owner.to_string(), "goal": parent["handle"], "idempotency_key": "issue-668-wrong-achieve"}),
        ),
        (
            64,
            "decompose",
            json!({"action": "decompose", "space": default_owner.to_string(), "goal": parent["handle"], "children": [{"schema_id": "core/simple-text-v1", "title": "wrong child", "text": "wrong child body", "body": {}}], "idempotency_key": "issue-668-wrong-decompose"}),
        ),
    ] {
        let refused =
            call_tool_raw(&client, &url, &session, bearer, id, "core_goal", arguments).await?;
        assert!(
            tool_error(refused)
                .to_ascii_lowercase()
                .contains("not found"),
            "{action} against the wrong owner must refuse without a write"
        );
    }

    let invalid_space = post_rpc_without_owner(
        &client,
        &url,
        &session,
        bearer,
        json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "core_goal", "arguments": {"action": "resume", "space": "unknown-space", "goal": goal_id, "idempotency_key": "issue-668-invalid"}}}),
    )
    .await?;
    assert!(tool_error(invalid_space).contains("unknown memory space"));

    let forgotten = tool_result(
        post_rpc_without_owner(
            &client,
            &url,
            &session,
            bearer,
            json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": "core_forget", "arguments": {"space": shared_key, "memory": shared_memory_id}}}),
        )
        .await?,
    )?;
    assert_eq!(forgotten, json!({"forgotten": [shared_memory_id]}));
    let forgotten_read = read_resource_without_owner(
        &client,
        &url,
        &session,
        bearer,
        &format!("proxiima://memory/{shared_memory_id}"),
    )
    .await?;
    assert!(
        forgotten_read.get("error").is_some(),
        "forgotten selected-space memory must be hidden by id: {forgotten_read}"
    );

    let restored = tool_result(
        post_rpc_without_owner(
            &client,
            &url,
            &session,
            bearer,
            json!({"jsonrpc": "2.0", "id": 8, "method": "tools/call", "params": {"name": "core_restore", "arguments": {"space": shared_key, "memory": shared_memory_id}}}),
        )
        .await?,
    )?;
    assert_eq!(restored, json!({"restored": [shared_memory_id]}));
    let restored_read = read_resource_without_owner(
        &client,
        &url,
        &session,
        bearer,
        &format!("proxiima://memory/{shared_memory_id}"),
    )
    .await?;
    assert!(
        restored_read.get("error").is_none(),
        "restored selected-space memory must be readable by id: {restored_read}"
    );

    let admin_url = proxiima_pg_testkit::db_url(&db_name);
    let admin = sqlx::PgPool::connect(&admin_url).await?;
    let stored_owner: uuid::Uuid =
        sqlx::query_scalar("SELECT owner_id FROM proxiima_core.goal WHERE t = $1")
            .bind(uuid::Uuid::parse_str(&goal_id)?)
            .fetch_one(&admin)
            .await?;
    assert_eq!(stored_owner, shared_owner.into_inner());
    let default_stored_owner: uuid::Uuid =
        sqlx::query_scalar("SELECT owner_id FROM proxiima_core.goal WHERE t = $1")
            .bind(uuid::Uuid::parse_str(&default_goal_id)?)
            .fetch_one(&admin)
            .await?;
    assert_eq!(default_stored_owner, default_owner.into_inner());
    let motivation: (Option<uuid::Uuid>, Vec<uuid::Uuid>) =
        sqlx::query_as("SELECT assignment_t, motivated_by FROM proxiima_core.goal WHERE t = $1")
            .bind(uuid::Uuid::parse_str(&goal_id)?)
            .fetch_one(&admin)
            .await?;
    assert_eq!(
        motivation,
        (None, vec![uuid::Uuid::parse_str(&perspective_id)?]),
        "exact motivating Perspective is stored in the selected space"
    );
    let refused_writes: i64 = sqlx::query_scalar(
        // A create's key is on its Goal row; an edit's only on its declaration.
        "SELECT (SELECT count(*) FROM proxiima_core.goal
                  WHERE request_id LIKE '%issue-668-wrong-%')
              + (SELECT count(*) FROM proxiima_core.goal_replay_declaration
                  WHERE request_id LIKE '%issue-668-wrong-%')",
    )
    .fetch_one(&admin)
    .await?;
    assert_eq!(refused_writes, 0, "wrong-space actions commit no goal rows");
    admin.close().await;

    handle.abort();
    let _ = handle.await;
    let reader_auth = Arc::new(TestHostAuth::with_subject_roles(
        shared_owner,
        UserId::new(uuid::Uuid::now_v7()),
        vec![(shared_owner, Role::viewer())],
    ));
    let (reader_handle, reader_addr) = start_host_auth_server_on_db(reader_auth, &db_name).await?;
    let reader_url = format!("http://{reader_addr}/mcp");
    let reader_session = initialize_without_owner(&client, &reader_url, bearer).await?;
    notify_without_owner(&client, &reader_url, &reader_session, bearer).await?;
    let goal_read = read_resource_without_owner(
        &client,
        &reader_url,
        &reader_session,
        bearer,
        &format!("proxiima://goal/{goal_id}"),
    )
    .await?;
    assert!(
        goal_read.get("error").is_none(),
        "shared-space reader can read the goal: {goal_read}"
    );
    let goal_payload: serde_json::Value = serde_json::from_str(
        goal_read["result"]["contents"][0]["text"]
            .as_str()
            .ok_or("goal resource content")?,
    )?;
    assert_eq!(
        goal_payload["evidence"],
        json!([private_id]),
        "shared-space reader sees the goal's declared private evidence UUID"
    );
    let absent_id = same_store_absent_id(&private_id)?;
    for memory in [&private_id, &absent_id] {
        let read = read_resource_without_owner(
            &client,
            &reader_url,
            &reader_session,
            bearer,
            &format!("proxiima://memory/{memory}"),
        )
        .await?;
        assert_eq!(read["error"]["code"], -32002, "{read}");
        assert_eq!(
            read["error"]["message"],
            format!("memory {memory} not found"),
            "shared-space reader cannot read private evidence: {read}"
        );
    }
    // A tool call says no more: the same answer as for a memory that was never there.
    let mut answers = Vec::new();
    for (id, memory) in [(94, &private_id), (95, &absent_id)] {
        let answer = call_tool_raw(
            &client,
            &reader_url,
            &reader_session,
            bearer,
            id,
            "core_think",
            json!({"seeds": [memory]}),
        )
        .await?;
        assert_eq!(answer["result"]["isError"], true, "{answer}");
        assert_eq!(
            answer["result"]["content"],
            json!([{"type": "text", "text": format!("memory {memory} not found")}]),
            "{answer}"
        );
        answers.push(answer["result"].to_string().replace(memory.as_str(), "ID"));
    }
    assert_eq!(answers[0], answers[1], "invisible and missing answer alike");
    reader_handle.abort();
    let _ = reader_handle.await;
    let viewer_default = OwnerId::from(proxiima_core::GroupId::new(uuid::Uuid::now_v7()));
    let catalog_subject = UserId::new(uuid::Uuid::now_v7());
    let catalog_auth = Arc::new(TestHostAuth::with_subject_roles(
        viewer_default,
        catalog_subject,
        vec![
            (viewer_default, Role::viewer()),
            (shared_owner, Role::admin()),
        ],
    ));
    // This subject's admin role on the shared group is stored membership
    // too: the shared-space set re-reads it before it writes
    // (`Proxiima.OwnerAuthority.recheckedAtCommit`).
    let membership_pool = sqlx::PgPool::connect(&proxiima_pg_testkit::db_url(&db_name)).await?;
    proxiima_storage_pg::test_fixtures::add_member(
        &membership_pool,
        proxiima_core::GroupId::new(shared_owner.into_inner()),
        OwnerId::from(catalog_subject),
        proxiima_core::Relation::Admin,
    )
    .await?;
    membership_pool.close().await;
    let (catalog_handle, catalog_addr) =
        start_host_auth_server_on_db(catalog_auth, &db_name).await?;
    let catalog_url = format!("http://{catalog_addr}/mcp");
    let catalog_session = initialize_without_owner(&client, &catalog_url, bearer).await?;
    notify_without_owner(&client, &catalog_url, &catalog_session, bearer).await?;
    let catalog = post_rpc_without_owner(
        &client,
        &catalog_url,
        &catalog_session,
        bearer,
        json!({"jsonrpc": "2.0", "id": 91, "method": "tools/list", "params": {}}),
    )
    .await?;
    let names = catalog["result"]["tools"]
        .as_array()
        .ok_or("tools/list array")?;
    assert!(
        names.iter().any(|tool| tool["name"] == "core_goal"),
        "a viewer of the default owner with Goal write elsewhere still sees core_goal"
    );
    let catalog_goal = call_tool_raw(
        &client,
        &catalog_url,
        &catalog_session,
        bearer,
        92,
        "core_goal",
        json!({"action": "set", "space": shared_owner.to_string(), "schema_id": "core/simple-text-v1", "title": "catalog shared goal", "text": "catalog shared goal body", "body": {}, "idempotency_key": "issue-668-catalog-shared"}),
    )
    .await?;
    let catalog_goal = tool_result(catalog_goal);
    assert!(catalog_goal.is_ok(), "{catalog_goal:?}");
    let default_refused = call_tool_raw(
        &client,
        &catalog_url,
        &catalog_session,
        bearer,
        93,
        "core_remember",
        json!({"title": "catalog default fact", "body": "catalog default fact body", "tags": []}),
    )
    .await?;
    assert!(
        tool_error(default_refused)
            .to_ascii_lowercase()
            .contains("not authorized"),
        "viewer default owner cannot write a Fact there"
    );
    common::stop_server(catalog_handle, &db_name).await?;
    Ok(())
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one HTTP fixture exercises start, stale-head refusal, state filter, recall, release/resume replay separation, and achieve"
)]
async fn goal_in_progress_start_release_filter_and_recall_over_mcp()
-> Result<(), Box<dyn std::error::Error>> {
    let db_name = create_db().await?;
    let owner = OwnerId::from(UserId::new(uuid::Uuid::now_v7()));
    let auth = Arc::new(TestHostAuth::with_roles(owner, Vec::new()));
    let (handle, addr) = start_host_auth_server_on_db(auth, &db_name).await?;
    let client = reqwest::Client::new();
    let url = format!("http://{addr}/mcp");
    let bearer = "Bearer host-token";
    let session = initialize_without_owner(&client, &url, bearer).await?;
    notify_without_owner(&client, &url, &session, bearer).await?;

    let active_goal = tool_result(
        call_tool_raw(
            &client,
            &url,
            &session,
            bearer,
            1,
            "core_goal",
            json!({
                "action": "set",
                "schema_id": "core/simple-text-v1",
                "title": "waiting goal",
                "text": "still waiting in queue",
                "body": {},
                "idempotency_key": "ip-mcp-waiting"
            }),
        )
        .await?,
    )?;
    let claimed_goal = tool_result(
        call_tool_raw(
            &client,
            &url,
            &session,
            bearer,
            2,
            "core_goal",
            json!({
                "action": "set",
                "schema_id": "core/simple-text-v1",
                "title": "claimed goal",
                "text": "actively worked by a session",
                "body": {},
                "idempotency_key": "ip-mcp-claimed"
            }),
        )
        .await?,
    )?;
    let claimed_id = claimed_goal["handle"]
        .as_str()
        .ok_or("claimed handle")?
        .to_owned();
    let claimed_series = claimed_goal["goal_handle"]
        .as_str()
        .ok_or("claimed series")?
        .to_owned();
    let waiting_series = active_goal["goal_handle"]
        .as_str()
        .ok_or("waiting series")?
        .to_owned();

    let started = tool_result(
        call_tool_raw(
            &client,
            &url,
            &session,
            bearer,
            3,
            "core_goal",
            json!({
                "action": "start",
                "goal": claimed_id,
                "idempotency_key": "ip-mcp-start"
            }),
        )
        .await?,
    )?;
    let started_id = started["handle"]
        .as_str()
        .ok_or("started handle")?
        .to_owned();

    // Starting the stale Active head again fails.
    let stale_start = call_tool_raw(
        &client,
        &url,
        &session,
        bearer,
        4,
        "core_goal",
        json!({
            "action": "start",
            "goal": claimed_id,
            "idempotency_key": "ip-mcp-start-stale"
        }),
    )
    .await?;
    assert!(!tool_error(stale_start).is_empty(), "stale start refused");

    let list_active = read_resource_without_owner(
        &client,
        &url,
        &session,
        bearer,
        "proxiima://goals?state=active",
    )
    .await?;
    let active_json: serde_json::Value = serde_json::from_str(
        list_active["result"]["contents"][0]["text"]
            .as_str()
            .ok_or("active goals content")?,
    )?;
    let active_handles: Vec<&str> = active_json["goals"]
        .as_array()
        .ok_or("active goals array")?
        .iter()
        .filter_map(|g| g["handle"].as_str())
        .collect();
    assert_eq!(active_handles, vec![waiting_series.as_str()]);

    let list_in_progress = read_resource_without_owner(
        &client,
        &url,
        &session,
        bearer,
        "proxiima://goals?state=in_progress",
    )
    .await?;
    let ip_json: serde_json::Value = serde_json::from_str(
        list_in_progress["result"]["contents"][0]["text"]
            .as_str()
            .ok_or("in_progress goals content")?,
    )?;
    let ip_goals = ip_json["goals"].as_array().ok_or("in_progress array")?;
    assert_eq!(ip_goals.len(), 1);
    assert_eq!(ip_goals[0]["handle"], claimed_series);
    assert_eq!(ip_goals[0]["state"], "InProgress");

    // `core_recall` surfaces both Active and InProgress goals.
    let recalled = tool_result(
        call_tool_raw(
            &client,
            &url,
            &session,
            bearer,
            5,
            "core_recall",
            json!({ "query": "queue session" }),
        )
        .await?,
    )?;
    let active_id = active_goal["handle"]
        .as_str()
        .ok_or("active handle")?
        .to_owned();
    let recalled_goals = serde_json::to_string(&recalled)?;
    assert!(
        recalled_goals.contains(&active_id),
        "recall includes Active goal: {recalled_goals}"
    );
    assert!(
        recalled_goals.contains(&started_id),
        "recall includes InProgress goal: {recalled_goals}"
    );

    // Release returns InProgress -> Active, and a different transition under
    // the same key conflicts instead of falsely replaying.
    let released = tool_result(
        call_tool_raw(
            &client,
            &url,
            &session,
            bearer,
            6,
            "core_goal",
            json!({
                "action": "release",
                "goal": started_id,
                "idempotency_key": "ip-mcp-release"
            }),
        )
        .await?,
    )?;
    let resume_same_key = call_tool_raw(
        &client,
        &url,
        &session,
        bearer,
        7,
        "core_goal",
        json!({
            "action": "resume",
            "goal": started_id,
            "idempotency_key": "ip-mcp-release"
        }),
    )
    .await?;
    assert_eq!(
        resume_same_key["result"]["isError"], true,
        "{resume_same_key}"
    );
    assert_eq!(
        resume_same_key["result"]["_meta"]["dev.proxiima/error"],
        json!({"code": "idempotency_conflict", "existing": released["handle"]}),
        "{resume_same_key}"
    );
    // core_goal takes no `supersedes`, so the text offers it only where it is taken.
    let text = resume_same_key["result"]["content"][0]["text"]
        .as_str()
        .ok_or("refusal text")?;
    assert!(
        text.starts_with("idempotency_conflict: ")
            && text
                .contains("use a new key for a new write and, where the refused tool or item takes `supersedes`"),
        "{text}"
    );

    let restarted = tool_result(
        call_tool_raw(
            &client,
            &url,
            &session,
            bearer,
            8,
            "core_goal",
            json!({
                "action": "start",
                "goal": released["handle"],
                "idempotency_key": "ip-mcp-restart"
            }),
        )
        .await?,
    )?;
    let achieved = tool_result(
        call_tool_raw(
            &client,
            &url,
            &session,
            bearer,
            9,
            "core_goal",
            json!({
                "action": "mark_achieved",
                "goal": restarted["handle"],
                "idempotency_key": "ip-mcp-achieve"
            }),
        )
        .await?,
    )?;
    assert!(achieved["handle"].as_str().is_some());

    common::stop_server(handle, &db_name).await?;
    Ok(())
}
