mod common;

use std::collections::{BTreeSet, HashMap};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::rsa::KeySize;
use aws_lc_rs::signature::{KeyPair as _, RSA_PKCS1_SHA256, RsaKeyPair};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use boon::{Compiler, Schemas};
use jsonwebtoken::DecodingKey;
use proxiima::{AuthorizationServers, Proxiima, ResourceServerMetadata};
use proxiima_auth_oidc::{OidcAuthConfig, OidcAuthenticator, OidcSubjectMap, StaticJwksResolver};
use proxiima_core::{OwnerAccessPort, OwnerId, SpiiceRegistry, UserId, provider_safe_tool_name};
use proxiima_mcp::ProxiimaMcpApp;
use serde_json::json;
use uuid::Uuid;

const KID: &str = "end-to-end-key";
const ISSUER: &str = "https://idp.end-to-end.test";
const AUDIENCE: &str = "proxiima-mcp";
const OUTPUT_SCHEMA_URL: &str = "https://proxiima.test/core-fact-output.json";

/// Ceiling on the serialized `tools/list` result for the authorized full
/// catalog. Clients that put every definition into context pay for each
/// char, so growth is a decision: trim prose or schema before raising it.
/// Measured in bytes when set (#375): 71,509 before, 42,601 after; 39,048
/// when proxiima-mcp stopped linking a spiice (#473); 41,175 when restore left
/// `core_forget` for its own `core_restore`, after trimming both tools' prose;
/// 41,267 when an unanswered store became `{store, why}` (#523); 43,586 when
/// retention added `core_retention` and `core_set_retention`, prose trimmed.
/// Goal collaboration adds six actions, typed access/use vocabularies and
/// `core_fork`; their descriptions are compacted before this bounded increase.
/// A search hit's `title` is output-schema structure, which carries no prose,
/// and the list measures 47,041.
/// 47,691 when `core_fork`, `core_goal`, and `core_set_retention` describe
/// every argument field.
/// 47,735 when `core_get_memory`'s output requires `created_at`, a field
/// that carries no prose.
/// 37,591 when every `outputSchema` shrank to the object root.
/// 32,443 when `core_goal`, `core_episode_commit`, `core_search_memories` and
/// `core_upload` kept one constraint line per input field, the teaching
/// moving to `proxiima://how-to`.
/// 33,400 when every tool lists its `title` twice (`title` and
/// `annotations.title`) and `object_payload` declares its type.
/// 33,625 when `core_search_memories` replaced `include_neighbor_edges` with
/// the typed `neighbor_edges` enum and `core_think` added `edges`.
/// 33,760 when `core_search_memories` added a listing's `skip`.
/// 33,904 when every tool declares readOnly, destructive and openWorld
/// hints; `core_membership` names each action's authority, prose trimmed.
/// 34,143 when `list_members` left `core_membership` for its own
/// `core_list_members`.
/// 34,207 when `core_think`'s title and description say it explores related
/// memories.
/// 34,399 when `core_goal` added `start` and `release` actions and
/// `core_recall` documented `Active`/`InProgress` Goals, prose trimmed.
/// 34,470 when `core_recall` says its question search leaves out schemas
/// declared out of recall, such as conversation turns, prose trimmed.
/// 34,480 when `core_search_memories` names a listing's larger page maximum.
/// 35,125 when the five inputs that take `supersedes` added `if_head`, one
/// line for all, the teaching in `proxiima://how-to`.
/// 35,436 when `core_search_memories` and `core_recall` say that turns stand in
/// `conversations` and that an answer names their tool and day where known.
/// 37,589 when `core_decide` arrived.
/// 39,405 when `core_share` arrived.
/// 39,645 when `core_decide` says that a change of one's own is a decision and
/// asks for its reason, and `core_remember` points to it.
/// 40,065 when `preview` left `core_share` for its own `core_preview_share`.
/// 40,233 when `core_search_memories` says how a query reads turns and their next line.
/// 40,467 when `core_recall` says where to read what the user is working on.
/// 40,494 when `observed_at` says when to use it.
/// 40,687 when `core_recall` takes the question once more in other words.
const TOOLS_LIST_BUDGET: usize = 40_687;

#[test]
fn an_explicit_object_root_constrains_every_union_branch() {
    for keyword in ["anyOf", "oneOf"] {
        let mut schema = json!({
            "type": "object",
            keyword: [{"type": "object"}, {"type": "string"}],
        });
        let original = schema.clone();
        proxiima_core::catalog::normalize_mcp_output_schema(&mut schema)
            .expect("an explicit object root already constrains the union");
        assert_eq!(schema, original);
        let mut compiler = Compiler::new();
        compiler.add_resource(OUTPUT_SCHEMA_URL, schema).unwrap();
        let mut schemas = Schemas::new();
        let index = compiler.compile(OUTPUT_SCHEMA_URL, &mut schemas).unwrap();
        schemas.validate(&json!({}), index).unwrap();
        for value in [
            json!("scalar"),
            json!(null),
            json!([]),
            json!(42),
            json!(true),
        ] {
            assert!(
                schemas.validate(&value, index).is_err(),
                "{keyword} cannot override the root object constraint: {value}"
            );
        }
    }
}

#[test]
fn composed_tools_publish_object_output_schemas() {
    let mut registry = SpiiceRegistry::new();
    <ProxiimaMcpApp as proxiima::spiice::SpiiceBundle>::register(&mut registry)
        .expect("compiled spiices register");
    let registry = registry.try_freeze().expect("compiled registry freezes");
    for tool in registry.list_mcp_tools() {
        assert_eq!(
            tool.output_schema["type"], "object",
            "{} must publish an object output root: {}",
            tool.name, tool.output_schema
        );
    }
    for name in ["core_goal", "core_fact", "core_membership", "core_upload"] {
        let tool = registry
            .list_mcp_tools()
            .iter()
            .find(|tool| tool.name == name)
            .expect("core union tool registered");
        let branches = tool.output_schema["anyOf"]
            .as_array()
            .expect("output union must remain intact");
        assert!(!branches.is_empty(), "{name} must retain its variants");
        assert!(branches.iter().all(|branch| branch["type"] == "object"));
    }
}

fn keypair() -> (RsaKeyPair, StaticJwksResolver) {
    let signing = RsaKeyPair::generate(KeySize::Rsa2048).expect("generate test RSA key");
    let dec = DecodingKey::from_rsa_der(signing.public_key().as_ref());
    let mut keys = HashMap::new();
    keys.insert(KID.to_string(), Arc::new(dec));
    (signing, StaticJwksResolver::new(keys))
}

fn mint(signing: &RsaKeyPair, sub: &str) -> String {
    let exp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600;
    let header = json!({"alg": "RS256", "kid": KID, "typ": "JWT"});
    let claims = json!({"iss": ISSUER, "aud": AUDIENCE, "sub": sub, "exp": exp});
    let signing_input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header).expect("serialize header")),
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).expect("serialize claims"))
    );
    let mut signature = vec![0; signing.public_modulus_len()];
    signing
        .sign(
            &RSA_PKCS1_SHA256,
            &SystemRandom::new(),
            signing_input.as_bytes(),
            &mut signature,
        )
        .expect("sign jwt");
    format!("{}.{}", signing_input, URL_SAFE_NO_PAD.encode(signature))
}

/// What the server printed before its listening line, and the URL that line
/// names; `None` when its output ended without one.
fn lines_before_listening(output: std::process::ChildStdout) -> Option<(Vec<String>, String)> {
    use std::io::BufRead as _;
    let mut before = Vec::new();
    for line in std::io::BufReader::new(output)
        .lines()
        .map_while(Result::ok)
    {
        if let Some((_, url)) = line.split_once("proxiima-mcp listening; POST ") {
            return Some((before, url.split_whitespace().next()?.to_owned()));
        }
        before.push(line);
    }
    None
}

/// The server at `url` lists `core_decide` and stores a decision through it,
/// in the space of `person`, whose client names no space.
async fn decide_with_the_default_profile(
    url: &str,
    signing: &RsaKeyPair,
    person: OwnerId,
) -> Result<(), Box<dyn std::error::Error>> {
    let client = reqwest::Client::new();
    let bearer = format!("Bearer {}", mint(signing, "migrate-cli"));
    let session = initialize(&client, url, &bearer, None).await?;
    initialized(&client, url, &session, &bearer).await?;
    let request = async |id: u64, method: &str, params: serde_json::Value| {
        let body = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        post_rpc(&client, url, Some(&session), &bearer, body).await
    };
    let listed = request(2, "tools/list", json!({})).await?;
    let names: Vec<_> = listed["result"]["tools"]
        .as_array()
        .ok_or("tools")?
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    if !names.contains(&"core_decide") {
        return Err(format!("core_decide is not offered by default: {names:?}").into());
    }
    let decide = json!({"name": "core_decide", "arguments": {
        "statement": "Every observation is kept",
        "rests_on": [{"said": "Keep them all.", "speaker": "person"}],
    }});
    let decided = request(3, "tools/call", decide).await?;
    let handle = decided["result"]["structuredContent"]["handle"]
        .as_str()
        .ok_or_else(|| format!("no decision was stored: {decided}"))?;
    let uri = format!("proxiima://memory/{handle}/why");
    let why = request(4, "resources/read", json!({"uri": uri})).await?;
    let text = why["result"]["contents"][0]["text"].as_str().ok_or("why")?;
    if !text.contains("Keep them all.") {
        return Err(format!("the decision lost its sentence: {why}").into());
    }
    let why: serde_json::Value = serde_json::from_str(text)?;
    let own = json!({"kind": "person", "owner": person.into_inner()});
    if why["decision"]["visible_to"] != own {
        return Err(format!("the decision is not in the person's own space: {why}").into());
    }
    Ok(())
}

/// Answer every request `listener` receives with 200 until one is an OTLP
/// metrics export whose body names `metric`: an instrument name is a plain
/// string in the protobuf payload.
async fn accept_export_naming(
    listener: &tokio::net::TcpListener,
    metric: &str,
) -> std::io::Result<()> {
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _};
    loop {
        let (stream, _) = listener.accept().await?;
        let mut stream = tokio::io::BufReader::new(stream);
        let mut request_line = String::new();
        stream.read_line(&mut request_line).await?;
        let mut length = 0;
        loop {
            let mut header = String::new();
            stream.read_line(&mut header).await?;
            let Some((name, value)) = header.trim_end().split_once(':') else {
                break;
            };
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().map_err(std::io::Error::other)?;
            }
        }
        let mut body = vec![0; length];
        stream.read_exact(&mut body).await?;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
            .await?;
        if request_line.starts_with("POST /v1/metrics ")
            && body
                .windows(metric.len())
                .any(|window| window == metric.as_bytes())
        {
            return Ok(());
        }
    }
}

/// `proxiima-mcp migrate`, end to end through the binary: a server refuses a
/// fresh database and names the migrate step, `migrate` brings the database
/// current, and a server then starts on it and pushes its metrics to the
/// OTLP endpoint its environment names. With no tool profile set, it offers an
/// agent `core_decide` and stores a decision. A misspelled `PROXIIMA_*` variable
/// in the environment is named in a warning, its value is not, and neither
/// command is refused for it.
#[tokio::test]
async fn migrate_brings_a_fresh_database_current_for_a_serving_start()
-> Result<(), Box<dyn std::error::Error>> {
    const UNKNOWN: &str = "PROXIIMA_STORE_NUMBR";
    const UNKNOWN_VALUE: &str = "unknown-setting-value";

    let db = proxiima_pg_testkit::SplitRoleDb::create("proxiima_mcp_migrate_cli", &[]).await?;
    let (signing, _) = keypair();
    let public = signing.public_key();
    let jwks = json!({"keys": [{
        "kty": "RSA",
        "kid": KID,
        "alg": "RS256",
        "use": "sig",
        "n": URL_SAFE_NO_PAD.encode(public.modulus().big_endian_without_leading_zero()),
        "e": URL_SAFE_NO_PAD.encode(public.exponent().big_endian_without_leading_zero()),
    }]})
    .to_string();
    let subject = UserId::new(Uuid::now_v7());
    let subject_map =
        json!([{"iss": ISSUER, "sub": "migrate-cli", "user_id": subject.into_inner()}]).to_string();
    let command = |subcommand: &str| {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_proxiima-mcp"));
        command
            .env_clear()
            .arg(subcommand)
            .args(["--database-url", db.runtime_url()])
            .envs([
                ("PROXIIMA_PLATFORM_DATABASE_URL", db.platform_url()),
                ("PROXIIMA_STORE_NUMBER", "0"),
                ("PROXIIMA_OIDC_ISSUER", ISSUER),
                ("PROXIIMA_OIDC_AUDIENCE", AUDIENCE),
                ("PROXIIMA_OIDC_JWKS_JSON", &jwks),
                ("PROXIIMA_OIDC_SUBJECT_MAP_JSON", &subject_map),
                ("PROXIIMA_PUBLIC_URL", "https://proxiima.test"),
                (UNKNOWN, UNKNOWN_VALUE),
            ]);
        command
    };

    let refused = command("serve").args(["--bind", "127.0.0.1:0"]).output()?;
    let stderr = String::from_utf8(refused.stderr)?;
    assert!(!refused.status.success(), "{stderr}");
    assert!(
        stderr.contains("run the host's `migrate` command"),
        "{stderr}"
    );

    let migrated = command("migrate").output()?;
    let stdout = String::from_utf8(migrated.stdout)?;
    let stderr = String::from_utf8(migrated.stderr)?;
    assert!(migrated.status.success(), "{stderr}");
    assert!(
        stdout.contains("migrate: the database is current"),
        "{stdout}"
    );
    assert!(
        stderr.contains(UNKNOWN),
        "the unknown name is logged: {stderr}"
    );
    assert!(
        !stderr.contains(UNKNOWN_VALUE),
        "its value is not: {stderr}"
    );

    let collector = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let mut server = command("serve")
        .args(["--bind", "127.0.0.1:0"])
        .env(
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            format!("http://{}", collector.local_addr()?),
        )
        // Milliseconds. A database gauge appears once its first read is in.
        .env("OTEL_METRIC_EXPORT_INTERVAL", "200")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    let output = server.stdout.take().ok_or("server stdout")?;
    let listening = tokio::task::spawn_blocking(move || lines_before_listening(output));
    let listening = tokio::time::timeout(std::time::Duration::from_mins(1), listening).await;
    let pushed = tokio::time::timeout(
        std::time::Duration::from_mins(1),
        accept_export_naming(&collector, "proxiima.embedding.jobs"),
    )
    .await;
    let decided = match &listening {
        Ok(Ok(Some((_, url)))) => {
            decide_with_the_default_profile(url, &signing, OwnerId::from(subject))
                .await
                .map_err(|error| error.to_string())
        }
        _ => Err("the server never listened".to_owned()),
    };
    server.kill()?;
    server.wait()?;
    let Ok(Ok(Some((log, _)))) = listening else {
        panic!("the server starts on the migrated database: {listening:?}");
    };
    decided?;
    let log = log.join("\n");
    assert!(log.contains(UNKNOWN), "the unknown name is logged: {log}");
    assert!(!log.contains(UNKNOWN_VALUE), "its value is not: {log}");
    assert!(
        matches!(pushed, Ok(Ok(()))),
        "the server exports a runtime metric to the endpoint: {pushed:?}"
    );
    Ok(())
}

#[tokio::test]
async fn oidc_host_auth_serves_tools_list() -> Result<(), Box<dyn std::error::Error>> {
    if proxiima_pg_testkit::admin_url_or_skip().is_none() {
        return Ok(());
    }
    // All-feature and shipped-default hosts have different projection tables.
    // Each catalog test boots a database for its actual linked spiices.
    let fixture = proxiima_pg_testkit::SplitRoleDb::create("mcp_catalog_e2e", &[]).await?;
    let runtime_url = fixture.runtime_url().to_owned();
    let platform_url = fixture.platform_url().to_owned();
    let subject = UserId::new(Uuid::now_v7());
    let owner_key = OwnerId::from(subject).to_string();
    let (signing, resolver) = keypair();
    let mut subject_map = OidcSubjectMap::new();
    subject_map.insert(ISSUER, "operator-sub", subject)?;
    let owner_access: Arc<dyn OwnerAccessPort> =
        Arc::new(common::owner_access(&runtime_url, &platform_url).await?);
    let authn = OidcAuthenticator::new(
        OidcAuthConfig {
            issuer: ISSUER.to_string(),
            jwks_uri: None,
            audience: AUDIENCE.to_string(),
            allowed_subjects: None,
            leeway_secs: 60,
        },
        Arc::new(resolver),
        subject_map,
        owner_access,
    )?;

    let running = Proxiima::<ProxiimaMcpApp>::app()
        .configure(|b| {
            b.served_surface(proxiima_core::ServedSurface::All)
                .database_url(runtime_url.clone())
                .store_number(0)
                .platform_database_url(platform_url.clone())
                .owner(OwnerId::from(subject))
                .authenticator(Arc::new(authn))
                .resource_metadata(ResourceServerMetadata {
                    public_url: "https://proxiima.end-to-end.test".to_string(),
                    authorization_servers: AuthorizationServers::Issuers(vec![ISSUER.to_string()]),
                    additional_scopes: Vec::new(),
                })
                .mcp_bind(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0))
        })
        .run()
        .await?;
    let addr = running.mcp_addr().ok_or("missing MCP listener address")?;
    let client = reqwest::Client::new();
    let url = format!("http://{addr}/mcp");
    let bearer = format!("Bearer {}", mint(&signing, "operator-sub"));
    let session_id = initialize(&client, &url, &bearer, Some(&owner_key)).await?;
    initialized(&client, &url, &session_id, &bearer).await?;
    let body = post_rpc(
        &client,
        &url,
        Some(&session_id),
        &bearer,
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
    )
    .await?;
    let listed = body["result"]["tools"].as_array().expect("tools");
    let names: Vec<_> = listed
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert!(names.contains(&"core_remember"), "got {names:?}");
    assert!(names.contains(&"core_goal"), "got {names:?}");

    let expected: BTreeSet<_> = running
        .host()
        .registry()
        .list_mcp_tools()
        .iter()
        .map(|tool| provider_safe_tool_name(tool.name))
        .collect();
    let actual: BTreeSet<_> = names.iter().map(|name| (*name).to_owned()).collect();
    assert_eq!(
        actual, expected,
        "the full authorized catalog must be listed"
    );
    for tool in listed {
        assert_eq!(
            tool["outputSchema"],
            json!({"type": "object"}),
            "tools/list carries the object root alone: {tool}"
        );
        assert_plain_input_schema(tool);
        assert_titled(tool);
    }
    assert_search_listing_schemas(listed, running.host().registry());
    let size = serde_json::to_string(&body["result"])?.len();
    assert!(
        size <= TOOLS_LIST_BUDGET,
        "tools/list is {size} bytes, over its {TOOLS_LIST_BUDGET}-byte budget"
    );

    assert_union_reply_matches_schema(
        &client,
        &url,
        &session_id,
        &bearer,
        running.host().registry(),
    )
    .await?;

    running.shutdown().await;
    Ok(())
}

fn assert_search_listing_schemas(
    listed: &[serde_json::Value],
    registry: &proxiima_core::SpiiceRegistryFrozen,
) {
    let search = listed
        .iter()
        .find(|tool| tool["name"] == "core_search_memories")
        .expect("search is served");
    let input = &search["inputSchema"];
    assert!(
        input["required"].as_array().is_none_or(|required| {
            !required
                .iter()
                .any(|field| field == "query" || field == "mode")
        }),
        "the served search accepts a listing without query or mode: {input}"
    );
    assert!(input["properties"]["exclude_schema_ids"]["maxItems"].is_number());
    // The listing publishes the object root alone; the typed contract is
    // the registered schema, which `OpenAPI` projects.
    let output = registered_output_schema(registry, "core_search_memories");
    assert!(
        !output["required"]
            .as_array()
            .expect("search output required fields")
            .iter()
            .any(|field| field == "mode"),
        "a listing omits mode: {output}"
    );
}

/// The full output schema a tool registered: what `tools/list` no longer
/// carries and `/v1/openapi.json` projects.
fn registered_output_schema<'a>(
    registry: &'a proxiima_core::SpiiceRegistryFrozen,
    name: &str,
) -> &'a serde_json::Value {
    &registry
        .list_mcp_tools()
        .iter()
        .find(|tool| provider_safe_tool_name(tool.name) == name)
        .unwrap_or_else(|| panic!("{name} registered"))
        .output_schema
}

/// One reply against the output schema its tool registered, as a strict
/// client holding the typed contract checks it.
fn assert_reply_matches_registered_schema(
    registry: &proxiima_core::SpiiceRegistryFrozen,
    name: &str,
    output: &serde_json::Value,
) {
    assert!(output.is_object(), "{name} replied {output}");
    let schema = registered_output_schema(registry, name);
    let url = format!("https://proxiima.test/{name}-output.json");
    let mut compiler = Compiler::new();
    compiler
        .add_resource(&url, schema.clone())
        .expect("published output schema loads");
    let mut schemas = Schemas::new();
    let index = compiler
        .compile(&url, &mut schemas)
        .expect("published output schema compiles");
    if let Err(error) = schemas.validate(output, index) {
        panic!("{name} structuredContent must validate against its output schema: {error:#}");
    }
}

/// A listed tool names itself for a person twice: `title`, which MCP gives
/// precedence, and `annotations.title`, the fallback older clients read.
fn assert_titled(tool: &serde_json::Value) {
    let title = tool["title"].as_str().unwrap_or_default();
    assert!(!title.is_empty(), "{tool} lists no title");
    assert_eq!(
        tool["annotations"]["title"].as_str(),
        Some(title),
        "{tool} lists no matching annotations.title"
    );
}

/// `tools/list` carries a plain JSON Schema input: no `$schema`, and every
/// property, nested ones included, declares a `type`, as a client that
/// validates typed schemas requires. Freeze refuses an unowned `x-` keyword.
///
/// The walk has two states. In a schema, every key is a keyword and its value
/// is entered, except the literal-valued `enum`, `const`, `default` and
/// `examples`. In a map of names (`properties`, `patternProperties`,
/// `dependentSchemas`, `dependencies`, `$defs`, `definitions`) every key is a
/// name, whatever it spells, and every value is a schema.
fn assert_plain_input_schema(tool: &serde_json::Value) {
    const NAME_MAPS: [&str; 6] = [
        "properties",
        "patternProperties",
        "dependentSchemas",
        "dependencies",
        "$defs",
        "definitions",
    ];
    fn visit(schema: &serde_json::Value, name: &str, path: &str) {
        match schema {
            serde_json::Value::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    visit(item, name, &format!("{path}/{index}"));
                }
            }
            serde_json::Value::Object(map) => {
                for (keyword, child) in map {
                    assert!(keyword != "$schema", "{name}: `{keyword}` at {path}");
                    if matches!(keyword.as_str(), "enum" | "const" | "default" | "examples") {
                        continue;
                    }
                    match child.as_object() {
                        Some(names) if NAME_MAPS.contains(&keyword.as_str()) => {
                            for (property, subschema) in names {
                                assert!(
                                    keyword != "properties" || subschema.get("type").is_some(),
                                    "{name}: `{property}` at {path} declares no type"
                                );
                                visit(subschema, name, &format!("{path}/{keyword}/{property}"));
                            }
                        }
                        _ => visit(child, name, &format!("{path}/{keyword}")),
                    }
                }
            }
            _ => {}
        }
    }
    let name = tool["name"].as_str().unwrap_or_default();
    visit(&tool["inputSchema"], name, "inputSchema");
}

#[test]
fn the_input_schema_walk_reads_property_names_as_names() {
    let typed = json!({"name": "t", "inputSchema": {"type": "object", "properties": {
        "default": {"type": "string"},
        "x-key": {"type": "string", "default": {"properties": {"untyped": {}}}},
    }}});
    assert_plain_input_schema(&typed);
    let untyped = json!({"name": "t", "inputSchema": {"type": "object", "properties": {
        "default": {"type": "string"},
        "nested": {"type": "object", "dependentSchemas": {"enum": {"properties": {"default": {}}}}},
    }}});
    let refused = std::panic::catch_unwind(|| {
        assert_plain_input_schema(&untyped);
    });
    assert!(
        refused.is_err(),
        "an untyped property named `default` passed"
    );
}

async fn assert_union_reply_matches_schema(
    client: &reqwest::Client,
    url: &str,
    session_id: &str,
    bearer: &str,
    registry: &proxiima_core::SpiiceRegistryFrozen,
) -> Result<(), Box<dyn std::error::Error>> {
    let cited_object_id = Uuid::now_v7().to_string();
    let called = post_rpc(
        client,
        url,
        Some(session_id),
        bearer,
        json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {
                "name": "core_fact",
                "arguments": {
                    "action": "facts_citing_object",
                    "cited_object_id": cited_object_id,
                },
            },
        }),
    )
    .await?;
    assert!(called.get("error").is_none(), "{called}");
    let output = &called["result"]["structuredContent"];
    assert!(output.is_object(), "{called}");
    assert_eq!(output["cited_object_id"], cited_object_id);
    assert_eq!(output["facts"], json!([]));
    assert_reply_matches_registered_schema(registry, "core_fact", output);

    // A write reply whose type skips a field when unset: the published
    // schema must not require what serde leaves out.
    let call = |id: u64, name: &str, arguments: serde_json::Value| {
        let request = json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": name, "arguments": arguments },
        });
        async move { post_rpc(client, url, Some(session_id), bearer, request).await }
    };
    let mut facts = Vec::new();
    for (id, title) in [(4, "first observation"), (5, "second observation")] {
        let remembered = call(
            id,
            "core_remember",
            json!({ "title": title, "body": format!("{title} for the schema check") }),
        )
        .await?;
        let output = &remembered["result"]["structuredContent"];
        assert_reply_matches_registered_schema(registry, "core_remember", output);
        facts.push(output["handle"].clone());
    }
    let derived = call(
        6,
        "core_derive",
        json!({
            "kind": "Abstraction",
            "title": "a pattern",
            "body": "a pattern over both observations",
            "source_handles": facts,
        }),
    )
    .await?;
    assert_reply_matches_registered_schema(
        registry,
        "core_derive",
        &derived["result"]["structuredContent"],
    );
    let found = call(
        7,
        "core_search_memories",
        json!({ "query": "observation", "mode": "lexical" }),
    )
    .await?;
    assert!(
        found.get("error").is_none(),
        "core_search_memories raw MCP reply: {found}"
    );
    assert!(
        found["result"]["structuredContent"].is_object(),
        "core_search_memories missing structuredContent: {found}"
    );
    assert_reply_matches_registered_schema(
        registry,
        "core_search_memories",
        &found["result"]["structuredContent"],
    );
    let spaces = call(8, "core_memory_spaces", json!({})).await?;
    assert_reply_matches_registered_schema(
        registry,
        "core_memory_spaces",
        &spaces["result"]["structuredContent"],
    );
    assert_a_turn_stands_apart(client, url, session_id, bearer, registry).await
}

/// A turn is served in `conversations` with its `turn`, the notes without one
/// in `memories`, from a search and from a recall, and both replies validate.
/// Runs after the two observations above are remembered.
async fn assert_a_turn_stands_apart(
    client: &reqwest::Client,
    url: &str,
    session_id: &str,
    bearer: &str,
    registry: &proxiima_core::SpiiceRegistryFrozen,
) -> Result<(), Box<dyn std::error::Error>> {
    let call = |id: u64, name: &str, arguments: serde_json::Value| {
        let request = json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": name, "arguments": arguments },
        });
        async move { post_rpc(client, url, Some(session_id), bearer, request).await }
    };
    let turn = call(
        20,
        "core_record_utterance",
        json!({
            "speaker": "user",
            "conversation_id": "schema-check",
            "text": "a third observation, said in a turn",
        }),
    )
    .await?;
    let turn = turn["result"]["structuredContent"]["handle"].clone();
    let found = call(
        21,
        "core_search_memories",
        json!({ "query": "observation", "mode": "lexical" }),
    )
    .await?;
    let output = &found["result"]["structuredContent"];
    assert_reply_matches_registered_schema(registry, "core_search_memories", output);
    let hits = output["memories"].as_array().expect("search hits");
    let turn_hit = &output["conversations"]["turns"][0];
    assert_eq!(turn_hit["memory"], turn, "{found}");
    assert_eq!(
        turn_hit["turn"],
        json!({"speaker": "user", "conversation_id": "schema-check", "tool": null,
            "said_at": null}),
        "{turn_hit}"
    );
    assert!(
        hits.len() > 1
            && hits
                .iter()
                .all(|hit| hit["memory"] != turn && hit.get("turn").is_none()),
        "no turn stands among the memories: {found}"
    );
    let recalled = call(23, "core_recall", json!({"query": "observation"})).await?;
    let output = &recalled["result"]["structuredContent"];
    assert_reply_matches_registered_schema(registry, "core_recall", output);
    assert_eq!(
        output["conversations"]["turns"][0]["handle"], turn,
        "{recalled}"
    );
    let batch = call(
        22,
        "core_record_utterance_batch",
        json!({"turns":[
            {"speaker":"agent","conversation_id":"schema-check","text":"A reply","idempotency_key":"reply"}
        ]}),
    )
    .await?;
    let output = &batch["result"]["structuredContent"];
    assert_reply_matches_registered_schema(registry, "core_record_utterance_batch", output);
    assert_eq!(output["results"][0]["idempotent_replay"], false);
    assert_the_conversation_is_served(client, url, session_id, bearer, &turn, &turn_hit["turn"])
        .await?;
    assert_a_decision_is_served_with_its_why(client, url, session_id, bearer, registry).await
}

/// The conversation read is listed as a resource template and answers over
/// MCP, with the `turn` the turn's hit carried.
async fn assert_the_conversation_is_served(
    client: &reqwest::Client,
    url: &str,
    session_id: &str,
    bearer: &str,
    turn: &serde_json::Value,
    on_the_hit: &serde_json::Value,
) -> Result<(), Box<dyn std::error::Error>> {
    let rpc = |id: u64, method: &str, params: serde_json::Value| {
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        async move { post_rpc(client, url, Some(session_id), bearer, request).await }
    };
    let templates = rpc(30, "resources/templates/list", json!({})).await?;
    assert!(
        templates["result"]["resourceTemplates"]
            .as_array()
            .expect("resource templates")
            .iter()
            .any(|template| template["uriTemplate"]
                == "proxiima://conversation{?id,space,from,limit,cursor}"),
        "{templates}"
    );
    let from = format!(
        "proxiima://conversation?from={}",
        turn.as_str().expect("the turn's handle")
    );
    let answered = rpc(31, "resources/read", json!({"uri": from})).await?;
    let text = answered["result"]["contents"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("a conversation page: {answered}"));
    let page: serde_json::Value = serde_json::from_str(text)?;
    assert_eq!(page["conversation_id"], "schema-check", "{page}");
    assert_eq!(page["turns"][0]["memory"], *turn, "{page}");
    assert_eq!(page["turns"][0]["turn"], *on_the_hit, "{page}");
    assert_eq!(on_the_hit["tool"], serde_json::Value::Null, "{on_the_hit}");
    assert_eq!(
        on_the_hit["said_at"],
        serde_json::Value::Null,
        "{on_the_hit}"
    );
    Ok(())
}

/// A client records a decision with a proven and a noted sentence and reads
/// its why. Runs after the turn above is stored.
async fn assert_a_decision_is_served_with_its_why(
    client: &reqwest::Client,
    url: &str,
    session_id: &str,
    bearer: &str,
    registry: &proxiima_core::SpiiceRegistryFrozen,
) -> Result<(), Box<dyn std::error::Error>> {
    let request = |id: u64, method: &str, params: serde_json::Value| {
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        async move { post_rpc(client, url, Some(session_id), bearer, request).await }
    };
    let decide = |id, rests_on: serde_json::Value| {
        request(
            id,
            "tools/call",
            json!({"name": "core_decide", "arguments": {
                "statement": "Every observation is kept", "rests_on": rests_on,
            }}),
        )
    };
    let listed = request(29, "tools/list", json!({})).await?;
    let tools = listed["result"]["tools"].as_array().ok_or("tools")?;
    assert!(tools.iter().any(|tool| tool["name"] == "core_decide"));
    let stored = "a third observation, said in a turn";
    let decided = decide(
        30,
        json!([
            {"said": stored, "speaker": "person", "conversation_id": "schema-check"},
            {"said": "Keep them all.", "speaker": "person"},
        ]),
    )
    .await?;
    let output = &decided["result"]["structuredContent"];
    assert_reply_matches_registered_schema(registry, "core_decide", output);
    let decision = output["handle"].as_str().ok_or("handle")?;
    let refused = decide(
        31,
        json!([{"turn": Uuid::now_v7(), "anchor": "observation"}]),
    )
    .await?;
    let output = &refused["result"]["structuredContent"];
    assert_reply_matches_registered_schema(registry, "core_decide", output);
    assert_eq!(output["refusals"][0]["code"], "turn_not_usable");

    let read = request(
        32,
        "resources/read",
        json!({"uri": format!("proxiima://memory/{decision}/why")}),
    )
    .await?;
    let text = read["result"]["contents"][0]["text"]
        .as_str()
        .ok_or("the why is served")?;
    let why: serde_json::Value = serde_json::from_str(text)?;
    let sentences: Vec<_> = why["sentences"]["items"]
        .as_array()
        .ok_or("sentences")?
        .iter()
        .map(|item| json!([item["text"], item["proof"], item["tool"]]))
        .collect();
    assert_eq!(
        json!(sentences),
        json!([[stored, "proven", null], ["Keep them all.", "noted", null]]),
        "{why}"
    );

    // Nobody shares into the one space this caller has, and the answers have
    // the shape the schemas give.
    let sentence = &why["sentences"]["items"][0]["sentence"];
    let unknown = Uuid::now_v7();
    for (id, tool, args, told) in [
        (
            33,
            "core_preview_share",
            json!({"decision": decision}),
            json!("no_write_role"),
        ),
        (
            34,
            "core_share",
            json!({"action": "share", "decision": decision, "to": unknown, "give": [sentence]}),
            json!("no_write_role"),
        ),
        (
            35,
            "core_share",
            json!({"action": "give", "decision": decision, "sentence": sentence}),
            json!("not_shared"),
        ),
        (
            36,
            "core_share",
            json!({"action": "take_back", "decision": decision, "sentence": sentence}),
            json!(null),
        ),
    ] {
        let answer = request(id, "tools/call", json!({"name": tool, "arguments": args})).await?;
        let output = &answer["result"]["structuredContent"];
        assert_reply_matches_registered_schema(registry, tool, output);
        assert_eq!(output["refusals"][0]["code"], told, "{answer}");
    }
    Ok(())
}

async fn initialize(
    client: &reqwest::Client,
    url: &str,
    bearer: &str,
    owner_key: Option<&str>,
) -> Result<String, Box<dyn std::error::Error>> {
    let mut request = client.post(url);
    if let Some(owner) = owner_key {
        request = request.header("X-Proxiima-Owner", owner);
    }
    let response = request
        .header("Origin", "http://localhost")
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
                "clientInfo": {"name": "e2e", "version": "0"}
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
    let _ = sse_json(response).await?;
    Ok(session_id)
}

async fn initialized(
    client: &reqwest::Client,
    url: &str,
    session_id: &str,
    bearer: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let response = client
        .post(url)
        .header("Origin", "http://localhost")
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

async fn post_rpc(
    client: &reqwest::Client,
    url: &str,
    session_id: Option<&str>,
    bearer: &str,
    body: serde_json::Value,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let mut request = client
        .post(url)
        .header("Origin", "http://localhost")
        .header("Authorization", bearer)
        .header("MCP-Protocol-Version", "2025-03-26")
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .json(&body);
    if let Some(session_id) = session_id {
        request = request.header("Mcp-Session-Id", session_id);
    }
    let response = request.send().await?;
    assert!(response.status().is_success(), "{}", response.status());
    sse_json(response).await
}

async fn sse_json(
    response: reqwest::Response,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let text = response.text().await?;
    for data in text.lines().filter_map(|line| line.strip_prefix("data:")) {
        let data = data.trim();
        if data.is_empty() {
            continue;
        }
        if let Ok(value) = serde_json::from_str(data) {
            return Ok(value);
        }
    }
    Err(format!("missing JSON SSE data in {text:?}").into())
}

/// The details of a refusal answered as a result whose text says `change`.
fn refusal_details(
    message: &serde_json::Value,
    change: &str,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let result = &message["result"];
    let text = result["content"][0]["text"].as_str().unwrap_or_default();
    if message.get("error").is_some() || result["isError"] != true || !text.contains(change) {
        return Err(format!("not a result that says {change:?}: {message}").into());
    }
    Ok(result["_meta"]["dev.proxiima/error"].clone())
}

/// #477: a changed-content replay returns `idempotency_conflict`, over MCP as
/// a result the model reads with `existing` in its `_meta`, over REST with
/// `existing` in the problem body, and so does a revision whose required head
/// has moved, as `head_moved`.
#[allow(clippy::too_many_lines)]
#[tokio::test]
async fn a_version_conflict_names_existing_on_mcp_and_rest()
-> Result<(), Box<dyn std::error::Error>> {
    if proxiima_pg_testkit::admin_url_or_skip().is_none() {
        return Ok(());
    }
    let fixture = proxiima_pg_testkit::SplitRoleDb::create("mcp_idempotency_e2e", &[]).await?;
    let runtime_url = fixture.runtime_url().to_owned();
    let platform_url = fixture.platform_url().to_owned();
    let subject = UserId::new(Uuid::now_v7());
    let owner_key = OwnerId::from(subject).to_string();
    let (signing, resolver) = keypair();
    let mut subject_map = OidcSubjectMap::new();
    subject_map.insert(ISSUER, "idem-operator-sub", subject)?;
    let owner_access: Arc<dyn OwnerAccessPort> =
        Arc::new(common::owner_access(&runtime_url, &platform_url).await?);
    let authn = OidcAuthenticator::new(
        OidcAuthConfig {
            issuer: ISSUER.to_string(),
            jwks_uri: None,
            audience: AUDIENCE.to_string(),
            allowed_subjects: None,
            leeway_secs: 60,
        },
        Arc::new(resolver),
        subject_map,
        owner_access,
    )?;

    let app = Proxiima::<ProxiimaMcpApp>::app().configure(|b| {
        b.served_surface(proxiima_core::ServedSurface::All)
            .database_url(runtime_url.clone())
            .store_number(0)
            .platform_database_url(platform_url.clone())
            .owner(OwnerId::from(subject))
            .authenticator(Arc::new(authn))
            .resource_metadata(ResourceServerMetadata {
                public_url: "https://proxiima.end-to-end.test".to_string(),
                authorization_servers: AuthorizationServers::Issuers(vec![ISSUER.to_string()]),
                additional_scopes: Vec::new(),
            })
            .mcp_bind(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0))
    });
    #[cfg(feature = "rest")]
    let app = app.configure(|b| b.rest_enabled(true));
    let running = app.run().await?;
    let addr = running.mcp_addr().ok_or("missing MCP listener address")?;
    let client = reqwest::Client::new();
    let mcp_url = format!("http://{addr}/mcp");
    let bearer = format!("Bearer {}", mint(&signing, "idem-operator-sub"));
    let session_id = initialize(&client, &mcp_url, &bearer, Some(&owner_key)).await?;
    initialized(&client, &mcp_url, &session_id, &bearer).await?;

    let first = post_rpc(
        &client,
        &mcp_url,
        Some(&session_id),
        &bearer,
        json!({
            "jsonrpc": "2.0", "id": 10, "method": "tools/call",
            "params": {
                "name": "core_remember",
                "arguments": {
                    "title": "idem e2e",
                    "body": "first body",
                    "tags": [],
                    "idempotency_key": "e2e-idem-key",
                },
            },
        }),
    )
    .await?;
    assert!(first.get("error").is_none(), "{first}");
    let handle = first["result"]["structuredContent"]["handle"]
        .as_str()
        .ok_or("handle")?
        .to_owned();

    let conflict = post_rpc(
        &client,
        &mcp_url,
        Some(&session_id),
        &bearer,
        json!({
            "jsonrpc": "2.0", "id": 11, "method": "tools/call",
            "params": {
                "name": "core_remember",
                "arguments": {
                    "title": "idem e2e",
                    "body": "changed body",
                    "tags": [],
                    "idempotency_key": "e2e-idem-key",
                },
            },
        }),
    )
    .await?;
    assert_eq!(
        refusal_details(
            &conflict,
            &format!("where the refused tool or item takes `supersedes`, name {handle} there")
        )?,
        json!({"code": "idempotency_conflict", "existing": handle}),
        "{conflict}"
    );

    #[cfg(feature = "rest")]
    {
        let rest = client
            .post(format!("http://{addr}/v1/tools/core_remember"))
            .header("Origin", "http://localhost")
            .header("Authorization", &bearer)
            .header("X-Proxiima-Owner", &owner_key)
            .header("Content-Type", "application/json")
            .header("Accept", "application/problem+json, application/json")
            .json(&json!({
                "title": "idem e2e",
                "body": "changed again",
                "tags": [],
                "idempotency_key": "e2e-idem-key",
            }))
            .send()
            .await?;
        assert_eq!(
            rest.status(),
            reqwest::StatusCode::CONFLICT,
            "{}",
            rest.status()
        );
        let problem: serde_json::Value = rest.json().await?;
        let ty = problem["type"].as_str().unwrap_or("");
        assert!(
            ty.contains("idempotency-conflict"),
            "type={ty}, body={problem}"
        );
        assert_eq!(problem["existing"], handle, "{problem}");
    }

    // A revision that requires the head and names an older version.
    let revise = |id: u64, key: &str, if_head: bool| {
        json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {
                "name": "core_remember",
                "arguments": {
                    "title": "idem e2e", "body": key, "tags": [],
                    "idempotency_key": key, "supersedes": handle, "if_head": if_head,
                },
            },
        })
    };
    let revised = post_rpc(
        &client,
        &mcp_url,
        Some(&session_id),
        &bearer,
        revise(12, "e2e-revised", false),
    )
    .await?;
    let head = revised["result"]["structuredContent"]["handle"].clone();
    assert!(head.is_string(), "{revised}");
    let stale = revise(13, "e2e-stale", true);
    let moved = post_rpc(&client, &mcp_url, Some(&session_id), &bearer, stale.clone()).await?;
    assert_eq!(
        refusal_details(&moved, "before you revise it")?,
        json!({"code": "head_moved", "existing": head}),
        "{moved}"
    );

    #[cfg(feature = "rest")]
    {
        let rest = client
            .post(format!("http://{addr}/v1/tools/core_remember"))
            .header("Origin", "http://localhost")
            .header("Authorization", &bearer)
            .header("X-Proxiima-Owner", &owner_key)
            .header("Content-Type", "application/json")
            .header("Accept", "application/problem+json, application/json")
            .json(&stale["params"]["arguments"])
            .send()
            .await?;
        assert_eq!(rest.status(), reqwest::StatusCode::CONFLICT);
        let problem: serde_json::Value = rest.json().await?;
        assert_eq!(
            problem["type"], "https://proxiima.dev/errors/head-moved",
            "{problem}"
        );
        assert_eq!(problem["existing"], head, "{problem}");
    }

    // A batch names the turn whose key holds another text.
    let turn = |key: &str, text: &str| json!({"idempotency_key": key, "conversation_id": "c", "speaker": "user", "text": text});
    let batch = |id: u64, second: &str| {
        json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {
                "name": "core_record_utterance_batch",
                "arguments": {"turns": [turn("e2e-turn-1", "one"), turn("e2e-turn-2", second)]},
            },
        })
    };
    let stored = post_rpc(
        &client,
        &mcp_url,
        Some(&session_id),
        &bearer,
        batch(20, "two"),
    )
    .await?;
    let stored = &stored["result"]["structuredContent"]["results"][1]["handle"];
    assert!(stored.is_string());
    let changed = post_rpc(
        &client,
        &mcp_url,
        Some(&session_id),
        &bearer,
        batch(21, "other"),
    )
    .await?;
    assert_eq!(
        refusal_details(&changed, "idempotency_conflict: turns[1]: ")?,
        json!({"code": "idempotency_conflict", "existing": stored}),
        "{changed}"
    );

    // The core tools' other two refusals that other arguments mend, and the
    // call each names.
    let call = |id: u64, name: &str, arguments: serde_json::Value| {
        json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": name, "arguments": arguments},
        })
    };
    let derive = |id: u64, kind: &str| {
        let args = json!({"kind": kind, "title": "t", "body": "b", "source_handles": [handle]});
        call(id, "core_derive", args)
    };
    let layered = post_rpc(
        &client,
        &mcp_url,
        Some(&session_id),
        &bearer,
        derive(14, "Perspective"),
    )
    .await?;
    assert_eq!(
        refusal_details(
            &layered,
            &format!("from Fact {handle}; name only Abstraction sources")
        )?,
        json!({"code": "layering_violation"}),
        "{layered}"
    );
    let search = |id: u64, mode: &str| {
        let args = json!({"query": "idem", "mode": mode});
        call(id, "core_search_memories", args)
    };
    let unsearched = post_rpc(
        &client,
        &mcp_url,
        Some(&session_id),
        &bearer,
        search(15, "semantic"),
    )
    .await?;
    assert_eq!(
        refusal_details(&unsearched, "set `mode` to hybrid or lexical")?,
        json!({"code": "spaces_unsearched", "unsearched_spaces": ["current"]}),
        "{unsearched}"
    );
    for mended in [
        derive(16, "Abstraction"),
        search(17, "hybrid"),
        search(18, "lexical"),
    ] {
        let reply = post_rpc(&client, &mcp_url, Some(&session_id), &bearer, mended).await?;
        assert_eq!(reply["result"]["isError"], false, "{reply}");
    }

    running.shutdown().await;
    Ok(())
}
