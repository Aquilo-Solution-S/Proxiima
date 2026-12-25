//! End-to-end checks for personal-space default owner selection on a plain
//! `proxiima-mcp` binary with default settings, exercised through the released
//! conversations plugin (`conversations.py`) and a loopback test OIDC issuer.

mod common;

use std::collections::HashMap;
use std::net::TcpListener as StdTcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::rsa::{KeySize, PublicKeyComponents};
use aws_lc_rs::signature::{KeyPair as _, RSA_PKCS1_SHA256, RsaKeyPair};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use proxiima::{OwnerId, UserId};
use proxiima_pg_testkit::SplitRoleDb;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const KID: &str = "personal-default-e2e-key";
const AUDIENCE: &str = "proxiima-mcp";
const MCP_PROTOCOL_VERSION: &str = "2025-06-18";

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct LoopbackIssuer {
    issuer_url: String,
    key: Arc<RsaKeyPair>,
    next_subject: Arc<Mutex<String>>,
    _task: tokio::task::JoinHandle<()>,
}

impl LoopbackIssuer {
    async fn start(initial_subject: &str) -> TestResult<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let issuer_url = format!("http://{addr}");
        let key =
            Arc::new(RsaKeyPair::generate(KeySize::Rsa2048).map_err(|_| "generate test RSA key")?);
        let next_subject = Arc::new(Mutex::new(initial_subject.to_owned()));
        let device_subjects: Arc<Mutex<HashMap<String, String>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let issuer_for_task = issuer_url.clone();
        let key_for_task = Arc::clone(&key);
        let next_for_task = Arc::clone(&next_subject);
        let devices_for_task = Arc::clone(&device_subjects);

        let task = tokio::spawn(async move {
            let mut next_device_id = 0_u64;
            while let Ok((mut socket, _)) = listener.accept().await {
                let issuer = issuer_for_task.clone();
                let key = Arc::clone(&key_for_task);
                let next_subject = Arc::clone(&next_for_task);
                let devices = Arc::clone(&devices_for_task);
                next_device_id += 1;
                let device_seq = next_device_id;
                tokio::spawn(async move {
                    let _ = handle_issuer_connection(
                        &mut socket,
                        &issuer,
                        &key,
                        &next_subject,
                        &devices,
                        device_seq,
                    )
                    .await;
                });
            }
        });

        Ok(Self {
            issuer_url,
            key,
            next_subject,
            _task: task,
        })
    }

    fn set_next_subject(&self, subject: &str) {
        subject.clone_into(&mut self.next_subject.lock().expect("subject lock"));
    }

    fn mint(&self, subject: &str) -> String {
        mint_jwt(&self.key, &self.issuer_url, subject, None)
    }

    fn mint_with_claims(&self, subject: &str, extra: &Value) -> String {
        mint_jwt(&self.key, &self.issuer_url, subject, Some(extra))
    }
}

fn jwks_json(key: &RsaKeyPair) -> String {
    let components: PublicKeyComponents<Vec<u8>> = key.public_key().into();
    json!({
        "keys": [{
            "kid": KID,
            "kty": "RSA",
            "alg": "RS256",
            "use": "sig",
            "n": URL_SAFE_NO_PAD.encode(&components.n),
            "e": URL_SAFE_NO_PAD.encode(&components.e),
        }]
    })
    .to_string()
}

fn mint_jwt(key: &RsaKeyPair, issuer: &str, subject: &str, extra: Option<&Value>) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    let header = json!({ "alg": "RS256", "kid": KID, "typ": "JWT" });
    let mut claims = json!({
        "iss": issuer,
        "aud": AUDIENCE,
        "sub": subject,
        "iat": now,
        "nbf": now,
        "exp": now + 3600,
    });
    if let Some(extra_obj) = extra.and_then(Value::as_object) {
        let map = claims.as_object_mut().expect("claims object");
        for (k, v) in extra_obj {
            map.insert(k.clone(), v.clone());
        }
    }
    let signing_input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header).expect("header")),
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).expect("claims")),
    );
    let mut signature = vec![0; key.public_modulus_len()];
    key.sign(
        &RSA_PKCS1_SHA256,
        &SystemRandom::new(),
        signing_input.as_bytes(),
        &mut signature,
    )
    .expect("sign jwt");
    format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(&signature))
}

#[allow(clippy::too_many_lines)]
async fn handle_issuer_connection(
    socket: &mut tokio::net::TcpStream,
    issuer: &str,
    key: &RsaKeyPair,
    next_subject: &Mutex<String>,
    devices: &Mutex<HashMap<String, String>>,
    device_seq: u64,
) -> std::io::Result<()> {
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 4096];
    let header_end = loop {
        let n = socket.read(&mut chunk).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let content_length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_length {
        let n = socket.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = String::from_utf8_lossy(&buf[header_end..header_end + content_length]).into_owned();
    let mut first_line = head.lines().next().unwrap_or_default().split_whitespace();
    let method = first_line.next().unwrap_or_default();
    let path = first_line.next().unwrap_or_default();

    let (status, response_body) = match (method, path) {
        (
            "GET",
            "/.well-known/oauth-authorization-server" | "/.well-known/openid-configuration",
        ) => (
            "200 OK",
            json!({
                "issuer": issuer,
                "jwks_uri": format!("{issuer}/jwks"),
                "registration_endpoint": format!("{issuer}/register"),
                "device_authorization_endpoint": format!("{issuer}/device"),
                "token_endpoint": format!("{issuer}/token"),
            })
            .to_string(),
        ),
        ("GET", "/jwks") => ("200 OK", jwks_json(key)),
        ("POST", "/register") => (
            "201 Created",
            json!({ "client_id": "test-plugin" }).to_string(),
        ),
        ("POST", "/device") => {
            let device_code = format!("device-{device_seq}");
            let subject = next_subject.lock().expect("subject lock").clone();
            devices
                .lock()
                .expect("devices lock")
                .insert(device_code.clone(), subject);
            (
                "200 OK",
                json!({
                    "device_code": device_code,
                    "user_code": "ABCD-1234",
                    "verification_uri": format!("{issuer}/verify"),
                    "interval": 1,
                })
                .to_string(),
            )
        }
        ("POST", "/token") => {
            let device_code = body
                .split('&')
                .find_map(|pair| pair.strip_prefix("device_code="))
                .unwrap_or_default();
            let subject = devices
                .lock()
                .expect("devices lock")
                .get(device_code)
                .cloned()
                .unwrap_or_else(|| next_subject.lock().expect("subject lock").clone());
            let access_token = mint_jwt(key, issuer, &subject, None);
            (
                "200 OK",
                json!({
                    "access_token": access_token,
                    "token_type": "Bearer",
                    "expires_in": 3600,
                })
                .to_string(),
            )
        }
        _ => ("404 Not Found", json!({ "error": "not_found" }).to_string()),
    };

    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
        response_body.len()
    );
    socket.write_all(response.as_bytes()).await?;
    socket.shutdown().await
}

fn free_loopback_port() -> TestResult<u16> {
    let listener = StdTcpListener::bind("127.0.0.1:0")?;
    Ok(listener.local_addr()?.port())
}

fn plugin_script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../plugins/proxiima-conversations/skills/conversations/conversations.py")
}

struct PlainServer {
    mcp_url: String,
    _child: ChildGuard,
    _database: SplitRoleDb,
    admin_pool: sqlx::PgPool,
}

async fn boot_plain_proxiima_mcp(
    db_prefix: &str,
    issuer_url: &str,
    subjects: &[(&str, UserId)],
) -> TestResult<PlainServer> {
    let database = SplitRoleDb::create(db_prefix, &[]).await?;
    let migrated = common::owner_import_command(&database, "0", "migrate").output()?;
    assert!(
        migrated.status.success(),
        "migrate failed: {}",
        String::from_utf8_lossy(&migrated.stderr)
    );

    let subject_map: Vec<Value> = subjects
        .iter()
        .map(|(sub, user_id)| {
            json!({
                "iss": issuer_url,
                "sub": sub,
                "user_id": user_id.into_inner().to_string(),
            })
        })
        .collect();
    let subject_map_json = serde_json::to_string(&subject_map)?;

    let port = free_loopback_port()?;
    let bind = format!("127.0.0.1:{port}");
    let public_url = format!("http://{bind}");
    let mcp_url = format!("{public_url}/mcp");

    let child = Command::new(env!("CARGO_BIN_EXE_proxiima-mcp"))
        .env_clear()
        .args(["--bind", &bind])
        .envs([
            ("DATABASE_URL", database.runtime_url()),
            ("PROXIIMA_PLATFORM_DATABASE_URL", database.platform_url()),
            ("PROXIIMA_STORE_NUMBER", "0"),
            ("PROXIIMA_PUBLIC_URL", public_url.as_str()),
            ("PROXIIMA_OIDC_ISSUER", issuer_url),
            ("PROXIIMA_OIDC_AUDIENCE", AUDIENCE),
            ("PROXIIMA_OIDC_SUBJECT_MAP_JSON", subject_map_json.as_str()),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut guard = ChildGuard(child);

    let client = reqwest::Client::new();
    let probe = format!("{public_url}/.well-known/oauth-protected-resource/mcp");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(status) = guard.0.try_wait()? {
            let mut stderr = String::new();
            if let Some(mut pipe) = guard.0.stderr.take() {
                std::io::Read::read_to_string(&mut pipe, &mut stderr)?;
            }
            return Err(format!("proxiima-mcp exited early ({status}): {stderr}").into());
        }
        if let Ok(resp) = client.get(&probe).send().await
            && resp.status().is_success()
        {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("timed out waiting for proxiima-mcp listener".into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let admin_pool = sqlx::PgPool::connect(&database.admin_url()).await?;
    Ok(PlainServer {
        mcp_url,
        _child: guard,
        _database: database,
        admin_pool,
    })
}

async fn run_plugin(home: &Path, args: &[&str]) -> TestResult<Output> {
    let home = home.to_path_buf();
    let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    let script = plugin_script();
    let output = tokio::task::spawn_blocking(move || {
        Command::new("python3")
            .arg(script)
            .args(&args)
            .env("HOME", &home)
            .env("PROXIIMA_CONVERSATIONS_HOME", &home)
            .output()
    })
    .await??;
    Ok(output)
}

fn assert_ok(output: &Output, label: &str) {
    assert!(
        output.status.success(),
        "{label} failed (status {:?})\nstdout: {}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

fn write_turn_file(path: &Path, conversation: &str, id: &str, text: &str) -> TestResult {
    let question = json!({
        "conversation": conversation,
        "id": id,
        "speaker": "user",
        "text": text,
        "at": "2026-04-01T08:00:00Z",
    });
    let answer = json!({
        "conversation": conversation,
        "id": format!("{id}-answer"),
        "speaker": "agent",
        "text": "Noted.",
        "at": "2026-04-01T08:00:05Z",
    });
    std::fs::write(path, format!("{question}\n{answer}\n"))?;
    Ok(())
}

async fn mcp_post(
    client: &reqwest::Client,
    mcp_url: &str,
    bearer: &str,
    session: Option<&str>,
    owner_header: Option<&str>,
    body: Value,
) -> TestResult<reqwest::Response> {
    let mut req = client
        .post(mcp_url)
        .header("Authorization", format!("Bearer {bearer}"))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", MCP_PROTOCOL_VERSION)
        .json(&body);
    if let Some(session) = session {
        req = req.header("Mcp-Session-Id", session);
    }
    if let Some(owner) = owner_header {
        req = req.header("X-Proxiima-Owner", owner);
    }
    Ok(req.send().await?)
}

async fn decode_mcp_reply(response: reqwest::Response) -> TestResult<Value> {
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let text = response.text().await?;
    if content_type.starts_with("text/event-stream") {
        for event in text.split("\n\n") {
            let data: String = event
                .lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .map(str::trim_start)
                .collect::<Vec<_>>()
                .join("\n");
            if data.is_empty() {
                continue;
            }
            if let Ok(value) = serde_json::from_str::<Value>(&data) {
                return Ok(value);
            }
        }
        return Err(format!("no JSON event in SSE stream: {text}").into());
    }
    Ok(serde_json::from_str(&text)?)
}

async fn open_default_session(
    client: &reqwest::Client,
    mcp_url: &str,
    bearer: &str,
) -> TestResult<String> {
    let init = mcp_post(
        client,
        mcp_url,
        bearer,
        None,
        None,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "personal-default-e2e", "version": "1" }
            }
        }),
    )
    .await?;
    assert_eq!(init.status(), reqwest::StatusCode::OK);
    let session = init
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .ok_or("missing Mcp-Session-Id")?
        .to_owned();
    let notif = mcp_post(
        client,
        mcp_url,
        bearer,
        Some(&session),
        None,
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    )
    .await?;
    assert!(notif.status().is_success());
    Ok(session)
}

async fn search_turns(
    client: &reqwest::Client,
    mcp_url: &str,
    bearer: &str,
    session: &str,
    query: &str,
) -> TestResult<Vec<Value>> {
    let resp = mcp_post(
        client,
        mcp_url,
        bearer,
        Some(session),
        None,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "core_search_memories",
                "arguments": {
                    "query": query,
                    "mode": "lexical",
                    "schema_id": "core/utterance-v1",
                    "include_body": true
                }
            }
        }),
    )
    .await?;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let rpc = decode_mcp_reply(resp).await?;
    let payload = rpc["result"]["structuredContent"]
        .as_object()
        .cloned()
        .map(Value::Object)
        .or_else(|| {
            rpc["result"]["content"][0]["text"]
                .as_str()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
        })
        .ok_or_else(|| format!("unexpected search reply: {rpc}"))?;
    Ok(payload["memories"].as_array().cloned().unwrap_or_default())
}

#[tokio::test]
async fn conversations_plugin_stores_and_reads_turn_in_personal_space_on_plain_proxiima_mcp()
-> TestResult {
    let alice = UserId::new(Uuid::now_v7());
    let alice_owner = OwnerId::from(alice);
    let issuer = LoopbackIssuer::start("alice").await?;
    let server = boot_plain_proxiima_mcp(
        "personal_default_plugin",
        &issuer.issuer_url,
        &[("alice", alice)],
    )
    .await?;

    let home = tempfile::tempdir()?;
    let turns = home.path().join("turns.jsonl");
    let phrase = "Plant the sweet peas after the last frost.";
    write_turn_file(&turns, "garden-plan", "1", phrase)?;

    assert_ok(
        &run_plugin(home.path(), &["connect", &server.mcp_url]).await?,
        "connect start",
    );
    assert_ok(
        &run_plugin(home.path(), &["connect", "--wait", "5"]).await?,
        "connect finish",
    );
    let sent = run_plugin(
        home.path(),
        &["send", "--file", turns.to_str().expect("utf8 path")],
    )
    .await?;
    assert_ok(&sent, "plugin send");

    let client = reqwest::Client::new();
    let bearer = issuer.mint("alice");
    let session = open_default_session(&client, &server.mcp_url, &bearer).await?;
    let hits = search_turns(&client, &server.mcp_url, &bearer, &session, "sweet peas").await?;
    assert_eq!(hits.len(), 1, "expected Alice's stored turn: {hits:?}");
    assert_eq!(hits[0]["owner"], alice_owner.to_string());
    assert_eq!(hits[0]["space"], "current");
    assert!(
        hits[0]["body"]
            .to_string()
            .contains("Plant the sweet peas after the last frost."),
        "stored body: {}",
        hits[0]
    );

    let stored_owners: Vec<Uuid> =
        sqlx::query_scalar("SELECT owner_id FROM proxiima_core.live_memory")
            .fetch_all(&server.admin_pool)
            .await?;
    assert_eq!(stored_owners, vec![alice_owner.into_inner(); 2]);
    Ok(())
}

#[tokio::test]
async fn another_persons_owner_header_is_refused_and_never_lands_in_callers_space() -> TestResult {
    let alice = UserId::new(Uuid::now_v7());
    let bob = UserId::new(Uuid::now_v7());
    let bob_owner = OwnerId::from(bob);
    let issuer = LoopbackIssuer::start("alice").await?;
    let server = boot_plain_proxiima_mcp(
        "personal_default_refusal",
        &issuer.issuer_url,
        &[("alice", alice), ("bob", bob)],
    )
    .await?;

    let client = reqwest::Client::new();
    let alice_bearer = issuer.mint("alice");

    // 1. Naming Bob's personal owner id in X-Proxiima-Owner is refused and does not open a session.
    let foreign_init = mcp_post(
        &client,
        &server.mcp_url,
        &alice_bearer,
        None,
        Some(&bob_owner.to_string()),
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "refusal-test", "version": "1" }
            }
        }),
    )
    .await?;
    assert_eq!(foreign_init.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert!(
        !foreign_init.headers().contains_key("mcp-session-id"),
        "refused owner header must not mint a session"
    );

    // 2. A write naming Bob's owner id is refused and writes nothing into Alice's or Bob's space.
    let foreign_write = mcp_post(
        &client,
        &server.mcp_url,
        &alice_bearer,
        None,
        Some(&bob_owner.to_string()),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "core_record_utterance",
                "arguments": {
                    "conversation_id": "forged",
                    "speaker": "user",
                    "text": "Must never be stored in either space.",
                    "idempotency_key": "forged/1"
                }
            }
        }),
    )
    .await?;
    assert_eq!(foreign_write.status(), reqwest::StatusCode::UNAUTHORIZED);

    // 3. A malformed X-Proxiima-Owner is 403 and never falls back to Alice's personal space.
    let malformed = mcp_post(
        &client,
        &server.mcp_url,
        &alice_bearer,
        None,
        Some("not-a-uuid"),
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "initialize",
            "params": {
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "refusal-test", "version": "1" }
            }
        }),
    )
    .await?;
    assert_eq!(malformed.status(), reqwest::StatusCode::FORBIDDEN);
    assert!(!malformed.headers().contains_key("mcp-session-id"));

    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM proxiima_core.live_memory")
        .fetch_one(&server.admin_pool)
        .await?;
    assert_eq!(
        rows, 0,
        "refused requests must not store a row in any space"
    );
    Ok(())
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn two_people_signing_in_land_in_isolated_personal_spaces() -> TestResult {
    let alice = UserId::new(Uuid::now_v7());
    let bob = UserId::new(Uuid::now_v7());
    let alice_owner = OwnerId::from(alice);
    let bob_owner = OwnerId::from(bob);
    assert_ne!(alice_owner, bob_owner);

    let issuer = LoopbackIssuer::start("alice").await?;
    let server = boot_plain_proxiima_mcp(
        "personal_default_isolation",
        &issuer.issuer_url,
        &[("alice", alice), ("bob", bob)],
    )
    .await?;

    let alice_home = tempfile::tempdir()?;
    let alice_turns = alice_home.path().join("alice.jsonl");
    write_turn_file(
        &alice_turns,
        "alice-garden",
        "1",
        "Alice planted lavender near the porch.",
    )?;
    issuer.set_next_subject("alice");
    assert_ok(
        &run_plugin(alice_home.path(), &["connect", &server.mcp_url]).await?,
        "alice connect start",
    );
    assert_ok(
        &run_plugin(alice_home.path(), &["connect", "--wait", "5"]).await?,
        "alice connect finish",
    );
    assert_ok(
        &run_plugin(
            alice_home.path(),
            &["send", "--file", alice_turns.to_str().expect("utf8 path")],
        )
        .await?,
        "alice send",
    );

    let bob_home = tempfile::tempdir()?;
    let bob_turns = bob_home.path().join("bob.jsonl");
    write_turn_file(
        &bob_turns,
        "bob-orchard",
        "1",
        "Bob pruned the apple tree in March.",
    )?;
    issuer.set_next_subject("bob");
    assert_ok(
        &run_plugin(bob_home.path(), &["connect", &server.mcp_url]).await?,
        "bob connect start",
    );
    assert_ok(
        &run_plugin(bob_home.path(), &["connect", "--wait", "5"]).await?,
        "bob connect finish",
    );
    assert_ok(
        &run_plugin(
            bob_home.path(),
            &["send", "--file", bob_turns.to_str().expect("utf8 path")],
        )
        .await?,
        "bob send",
    );

    let client = reqwest::Client::new();
    let alice_bearer = issuer.mint("alice");
    let bob_bearer = issuer.mint("bob");
    let alice_session = open_default_session(&client, &server.mcp_url, &alice_bearer).await?;
    let bob_session = open_default_session(&client, &server.mcp_url, &bob_bearer).await?;

    let alice_own = search_turns(
        &client,
        &server.mcp_url,
        &alice_bearer,
        &alice_session,
        "lavender",
    )
    .await?;
    assert_eq!(alice_own.len(), 1);
    assert_eq!(alice_own[0]["owner"], alice_owner.to_string());

    let alice_sees_bob = search_turns(
        &client,
        &server.mcp_url,
        &alice_bearer,
        &alice_session,
        "apple tree",
    )
    .await?;
    assert!(
        alice_sees_bob.is_empty(),
        "Alice must not read Bob's turn: {alice_sees_bob:?}"
    );

    let bob_own = search_turns(
        &client,
        &server.mcp_url,
        &bob_bearer,
        &bob_session,
        "apple tree",
    )
    .await?;
    assert_eq!(bob_own.len(), 1);
    assert_eq!(bob_own[0]["owner"], bob_owner.to_string());

    let bob_sees_alice = search_turns(
        &client,
        &server.mcp_url,
        &bob_bearer,
        &bob_session,
        "lavender",
    )
    .await?;
    assert!(
        bob_sees_alice.is_empty(),
        "Bob must not read Alice's turn: {bob_sees_alice:?}"
    );

    let mut stored_owners: Vec<Uuid> =
        sqlx::query_scalar("SELECT owner_id FROM proxiima_core.live_memory ORDER BY owner_id")
            .fetch_all(&server.admin_pool)
            .await?;
    let mut expected_owners = vec![
        alice_owner.into_inner(),
        alice_owner.into_inner(),
        bob_owner.into_inner(),
        bob_owner.into_inner(),
    ];
    stored_owners.sort();
    expected_owners.sort();
    assert_eq!(stored_owners, expected_owners);
    Ok(())
}

/// A mapped sender whose token carries an `owner` claim on a store with no
/// forwarder policy for that sender gets no personal default: opening an MCP
/// session without `X-Proxiima-Owner` is refused with 403 and stores nothing,
/// rather than pooling multiple people's forwarded calls into the sender's own
/// personal space.
#[tokio::test]
async fn unconfigured_forwarder_with_owner_claim_is_refused_and_stores_nothing() -> TestResult {
    let sender = UserId::new(Uuid::now_v7());
    let person_a = Uuid::now_v7();
    let person_b = Uuid::now_v7();
    let issuer = LoopbackIssuer::start("sender").await?;
    let server = boot_plain_proxiima_mcp(
        "personal_default_unconfigured_fwd",
        &issuer.issuer_url,
        &[("sender", sender)],
    )
    .await?;

    let client = reqwest::Client::new();
    let init_body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "unconfigured-forwarder-test", "version": "1" }
        }
    });

    for (label, extra) in [
        (
            "person A forwarded claim",
            json!({
                "owner": person_a.to_string(),
                "by": person_a.to_string(),
                "via": Value::Null,
                "read": "perspective",
                "goals": "reads",
            }),
        ),
        (
            "person B forwarded claim",
            json!({
                "owner": person_b.to_string(),
                "by": person_b.to_string(),
                "via": Value::Null,
                "read": "perspective",
                "goals": "reads",
            }),
        ),
        ("null owner claim", json!({ "owner": Value::Null })),
        ("non-string owner claim", json!({ "owner": 42 })),
    ] {
        let token = issuer.mint_with_claims("sender", &extra);
        let init = mcp_post(
            &client,
            &server.mcp_url,
            &token,
            None,
            None,
            init_body.clone(),
        )
        .await?;
        assert_eq!(
            init.status(),
            reqwest::StatusCode::FORBIDDEN,
            "{label} without X-Proxiima-Owner must be refused with 403"
        );
        assert!(
            !init.headers().contains_key("mcp-session-id"),
            "{label} must not mint a session"
        );
    }

    let row_count: i64 = sqlx::query_scalar("SELECT count(*) FROM proxiima_core.live_memory")
        .fetch_one(&server.admin_pool)
        .await?;
    assert_eq!(row_count, 0, "nothing must be stored");
    Ok(())
}
