//! The stock host's `core_read_url` against a real object store: a reader the
//! delivery admission admits gets one signed GET on the public endpoint
//! (`Proxiima.Citations.signedLinkSeconds`); everyone else gets no link.

use std::sync::Arc;

use proxiima::{AuthPath, AuthzContext, CitedBlobDeliveryRequest, OwnerId, Role, ScopeKey, UserId};
use proxiima_blob_s3::{CitedBlobUploadPrepareTs, S3RuntimeConfig};
use proxiima_core::storage_ports::CitedBlobService;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::*;

const READ_URL: &str = "core_read_url";
const FILE: &[u8] = b"<html>a cited file, served as a download</html>";

/// The S3 lane's store, as the process environment names it, and the
/// public endpoint a link is signed for: the store's own endpoint, which
/// the test reaches.
fn s3_env(public: bool) -> TestResult<Vec<(String, String)>> {
    let mut env: Vec<(String, String)> = [
        "PROXIIMA_S3_BUCKET",
        "PROXIIMA_S3_REGION",
        "PROXIIMA_S3_ACCESS_KEY_ID",
        "PROXIIMA_S3_SECRET_ACCESS_KEY",
        "PROXIIMA_S3_ENDPOINT_URL",
        "PROXIIMA_PLAINTEXT_HOSTS",
    ]
    .into_iter()
    .filter_map(|name| {
        std::env::var(name)
            .ok()
            .map(|value| (name.to_owned(), value))
    })
    .collect();
    env.push(("PROXIIMA_S3_FORCE_PATH_STYLE".into(), "true".into()));
    if public {
        let endpoint = std::env::var("PROXIIMA_S3_ENDPOINT_URL")
            .map_err(|_| "the S3 lane names PROXIIMA_S3_ENDPOINT_URL")?;
        env.push(("PROXIIMA_S3_PUBLIC_ENDPOINT_URL".into(), endpoint));
    }
    Ok(env)
}

async fn boot_s3(stack: &Stack, public: bool) -> TestResult<(RunningProxiima, String)> {
    let env = s3_env(public)?;
    let overrides: Vec<(&str, &str)> = env
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    stack.boot(&overrides).await
}

/// A trusted host's context holding `role` in `owner` alone.
fn host_authz(owner: OwnerId, role: Role) -> TestResult<AuthzContext> {
    Ok(proxiima_core::test_fixtures::authenticated_context(
        AuthzContext::for_subject_with_role(
            UserId::new(Uuid::now_v7()),
            [(owner, role)],
            AuthPath::HostBearer,
        )
        .narrowed_to_owner(owner)
        .ok_or("the host resolved this owner")?,
    ))
}

/// Run `write` on the platform scope, as the host writes memberships.
async fn on_platform(
    stack: &Stack,
    write: impl AsyncFnOnce(&mut sqlx::PgConnection) -> Result<(), proxiima_core::StorageError>,
) -> TestResult {
    let pool = sqlx::PgPool::connect(stack.database.platform_url()).await?;
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
        .execute(&mut *tx)
        .await?;
    write(&mut tx).await?;
    tx.commit().await?;
    pool.close().await;
    Ok(())
}

/// A file uploaded into `group` and cited by its upload Fact, as the host's
/// own upload path stores it; its cited object id.
async fn upload_into(stack: &Stack, running: &RunningProxiima, group: Uuid) -> TestResult<Uuid> {
    let owner = OwnerId::new(group);
    let authz = host_authz(owner, Role::admin())?;
    // The host's admin role is stored membership, read again at commit.
    let admin = sqlx::PgPool::connect(&stack.database.admin_url()).await?;
    proxiima::testkit::store_sealed_memberships(&admin, &authz).await?;
    admin.close().await;
    let store = running.blobs().ok_or("an S3 store")?.clone();
    let prepared = store
        .prepare_upload(
            &authz,
            CitedBlobUploadPrepareTs {
                owner,
                filename: "page.html".into(),
                mime: "text/html".into(),
                byte_len: FILE.len() as u64,
            },
        )
        .await?;
    let config = S3RuntimeConfig {
        force_path_style: true,
        ..S3RuntimeConfig::from_env()?
    };
    config
        .client()
        .put_object()
        .bucket(&config.bucket)
        .key(format!("pending/{}", prepared.upload_id))
        .body(FILE.to_vec().into())
        .send()
        .await?;
    let completed = running
        .host()
        .engine()
        .complete_upload_as_fact(
            &CitedBlobService::new(Arc::new(store)),
            &authz,
            owner,
            &prepared.upload_id,
            &[],
        )
        .await?;
    Ok(Uuid::parse_str(&completed.blob.cited_object_id)?)
}

fn read_url_args(cited: Uuid, space: Uuid) -> Value {
    json!({"name": READ_URL, "arguments": {
        "cited_object_id": cited.to_string(),
        "space": space.to_string(),
    }})
}

/// One `core_read_url` call; `None` when the request itself was refused.
async fn ask(
    client: &reqwest::Client,
    base: &str,
    bearer: &str,
    session: &str,
    cited: Uuid,
    space: Uuid,
) -> TestResult<Option<Value>> {
    let response = mcp_post(client, base, bearer)
        .header("Mcp-Session-Id", session)
        .json(&json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": read_url_args(cited, space),
        }))
        .send()
        .await?;
    if !response.status().is_success() {
        return Ok(None);
    }
    // A refusal before the tool runs is one plain JSON-RPC error, not a stream.
    let plain = response
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|kind| kind.as_bytes().starts_with(b"application/json"));
    if plain {
        return Ok(Some(response.json().await?));
    }
    Ok(Some(sse_json(response).await?))
}

/// The answer's link, or why there is none.
fn link_of(answer: Option<&Value>) -> Result<&Value, String> {
    let answer = answer.ok_or("the request was refused")?;
    if answer["result"]["isError"] == json!(true) || answer.get("error").is_some() {
        return Err(answer.to_string());
    }
    Ok(&answer["result"]["structuredContent"])
}

fn assert_no_link(answer: Option<&Value>, case: &str) {
    let refused = link_of(answer);
    assert!(refused.is_err(), "{case} got a link: {refused:?}");
    if let Some(answer) = answer {
        assert!(
            !answer.to_string().contains("X-Amz-Signature"),
            "{case}: {answer}"
        );
    }
}

async fn get(url: &str) -> TestResult<reqwest::Response> {
    Ok(reqwest::Client::new().get(url).send().await?)
}

/// The link's lifetime, measured on the link's own signing time
/// (`X-Amz-Date`, whole seconds) rather than on the caller's clock: the
/// server reads its clock after the caller read its own, and truncates it to
/// the second, so `expires_at - asked_at` is `300 s` plus however many whole
/// seconds the server's clock sits past the caller's. The window holds when
/// the link is signed during the call, lives `X-Amz-Expires` = 300 s, and
/// the answered `expires_at` is the end of that signed window.
fn assert_link_window(
    read_url: &str,
    expires_at: OffsetDateTime,
    asked_at: OffsetDateTime,
    answered_at: OffsetDateTime,
) -> TestResult {
    let query: HashMap<_, _> = reqwest::Url::parse(read_url)?
        .query_pairs()
        .into_owned()
        .collect();
    let format = time::format_description::parse_borrowed::<2>(
        "[year][month][day]T[hour][minute][second]Z",
    )?;
    let signed_at =
        time::PrimitiveDateTime::parse(query.get("X-Amz-Date").ok_or("X-Amz-Date")?, &format)?
            .assume_utc();
    let lifetime =
        time::Duration::seconds(query.get("X-Amz-Expires").ok_or("X-Amz-Expires")?.parse()?);
    if lifetime != time::Duration::seconds(300) {
        return Err(format!("a link lives at most 300 s, signed for {lifetime}").into());
    }
    if expires_at != signed_at + lifetime {
        return Err(format!(
            "expires_at {expires_at} is not the signed window's end {signed_at} + {lifetime}"
        )
        .into());
    }
    if signed_at < asked_at.replace_nanosecond(0)? || signed_at > answered_at {
        return Err(
            format!("signed at {signed_at}, outside the call {asked_at}..{answered_at}").into(),
        );
    }
    Ok(())
}

/// Planted clocks across a second boundary: the caller reads `08:00:00.9`,
/// the server reads `08:00:01.1` and signs at `08:00:01`. The caller-clock
/// span, `expires_at - asked_at`, is then 300.1 s and the old assertion
/// fails on a correct link; the link's own window passes, and a link whose
/// answered expiry disagrees with its signature, or that lives longer, does
/// not.
#[test]
fn the_lifetime_is_measured_on_the_links_own_signing_time() {
    let at = |seconds, millis| {
        OffsetDateTime::from_unix_timestamp(1_800_000_000 + i64::from(seconds)).unwrap()
            + time::Duration::milliseconds(millis)
    };
    let (asked_at, answered_at) = (at(0, 900), at(1, 200));
    let expires_at = at(301, 0);
    let url = |expires: u32| {
        format!("https://files.example/b/k?X-Amz-Date=20270115T080001Z&X-Amz-Expires={expires}")
    };

    assert!(
        expires_at - asked_at > time::Duration::seconds(300),
        "the old caller-clock measure fails on this correct link"
    );
    assert_link_window(&url(300), expires_at, asked_at, answered_at).unwrap();
    assert!(assert_link_window(&url(300), at(302, 0), asked_at, answered_at).is_err());
    assert!(assert_link_window(&url(301), at(302, 0), asked_at, answered_at).is_err());
    assert!(assert_link_window(&url(300), expires_at, at(2, 0), at(3, 0)).is_err());
}

/// A forwarded reader of the Group gets one signed GET of the cited file on
/// the public endpoint; the GET returns the uploaded bytes as a download;
/// the answer names the expiry, at most the ledger's lifetime away, and the
/// file's name, type and length. A link signed longer ago than that
/// lifetime is refused by the object store itself.
#[tokio::test]
#[ignore = "needs the S3 lane: set PROXIIMA_S3_*"]
async fn a_forwarded_reader_gets_one_signed_download_of_the_cited_file() {
    let stack = Stack::new().await;
    let result: TestResult = async {
        let (running, base) = boot_s3(&stack, true).await?;
        let client = reqwest::Client::new();
        let group = stack.new_group().await?;
        let cited = upload_into(&stack, &running, group).await?;
        let reader = stack.idp.bearer_for_owner(FORWARDER_SUB, group)?;
        let session = open_session(&client, &base, &reader, Some(&group_key(group))).await?;

        let listed = mcp_rpc(
            &client,
            &base,
            &reader,
            &session,
            "tools/list",
            &json!({}),
            &[],
        )
        .await?;
        let tool = listed["result"]["tools"]
            .as_array()
            .and_then(|tools| tools.iter().find(|tool| tool["name"] == READ_URL))
            .ok_or_else(|| format!("{READ_URL} is not listed: {listed}"))?;
        assert_eq!(tool["annotations"]["readOnlyHint"], json!(true), "{tool}");

        let asked_at = OffsetDateTime::now_utc();
        let answer = ask(&client, &base, &reader, &session, cited, group).await?;
        let answered_at = OffsetDateTime::now_utc();
        let link = link_of(answer.as_ref())?;
        assert_eq!(link["filename"], "page.html", "{link}");
        assert_eq!(link["mime"], "text/html", "{link}");
        assert_eq!(link["byte_len"], FILE.len(), "{link}");
        let expires_at =
            OffsetDateTime::parse(link["expires_at"].as_str().ok_or("expires_at")?, &Rfc3339)?;
        assert!(expires_at > asked_at, "{link}");

        let read_url = link["read_url"].as_str().ok_or("read_url")?;
        assert_link_window(read_url, expires_at, asked_at, answered_at)?;
        let url = reqwest::Url::parse(read_url)?;
        let public = reqwest::Url::parse(&std::env::var("PROXIIMA_S3_ENDPOINT_URL")?)?;
        assert_eq!(url.origin(), public.origin(), "on the public endpoint");
        let bucket = std::env::var("PROXIIMA_S3_BUCKET")?;
        assert!(
            url.path().starts_with(&format!("/{bucket}/")),
            "path-style under the bucket: {url}"
        );
        let query: HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(query["X-Amz-Expires"], "300", "{url}");

        let fetched = get(read_url).await?;
        assert_eq!(fetched.status(), StatusCode::OK);
        let headers = fetched.headers().clone();
        assert_eq!(
            headers[header::CONTENT_TYPE],
            "application/octet-stream",
            "a download, never a page"
        );
        assert!(
            headers[header::CONTENT_DISPOSITION]
                .to_str()?
                .starts_with("attachment"),
            "{headers:?}"
        );
        assert_eq!(fetched.bytes().await?.as_ref(), FILE);

        // The store refuses a link whose signed lifetime has passed.
        let delivery = running
            .blob_delivery(ScopeKey::parse("core_fact:citation_of_fact")?)?
            .ok_or("an S3 store")?;
        let host = host_authz(OwnerId::new(group), Role::viewer())?;
        let admission = delivery
            .authorize_delivery(
                &host,
                CitedBlobDeliveryRequest::Owner {
                    owner: OwnerId::new(group),
                    cited_object_id: cited,
                },
            )
            .await?;
        let spent = running
            .blobs()
            .and_then(proxiima_blob_s3::CitedBlobStore::read_link_signer)
            .ok_or("a public endpoint")?
            .sign(admission, asked_at - time::Duration::seconds(301))
            .await?;
        assert_eq!(
            get(&spent.read_url).await?.status(),
            StatusCode::FORBIDDEN,
            "a link older than its lifetime reads nothing"
        );

        running.shutdown().await;
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("the forwarded reader's signed download");
}

/// No link reaches a forwarded caller without a read role in the Group, nor
/// one reading another space: a readable space that does not hold the
/// object, or the object's space the credential does not reach.
#[tokio::test]
#[ignore = "needs the S3 lane: set PROXIIMA_S3_*"]
async fn no_link_without_a_read_role_or_for_another_space() {
    let stack = Stack::new().await;
    let result: TestResult = async {
        let (running, base) = boot_s3(&stack, true).await?;
        let client = reqwest::Client::new();
        let group = stack.new_group().await?;
        let other = stack.new_group().await?;
        let cited = upload_into(&stack, &running, group).await?;
        let writer = proxiima_core::WriterAttribution {
            by: group,
            via: None,
        };

        let unread = stack.idp.bearer_with_claims(
            FORWARDER_SUB,
            Some((group, writer)),
            &[("read", json!("none"))],
        )?;
        let answer = match initialize(&client, &base, &unread, Some(&group_key(group))).await? {
            response if response.status().is_success() => {
                let session =
                    open_session(&client, &base, &unread, Some(&group_key(group))).await?;
                ask(&client, &base, &unread, &session, cited, group).await?
            }
            _ => None,
        };
        assert_no_link(answer.as_ref(), "a reader without a read role");

        let elsewhere = stack.idp.bearer_for_owner(FORWARDER_SUB, other)?;
        let session = open_session(&client, &base, &elsewhere, Some(&group_key(other))).await?;
        let answer = ask(&client, &base, &elsewhere, &session, cited, other).await?;
        assert_no_link(answer.as_ref(), "a space that does not hold the object");
        let answer = ask(&client, &base, &elsewhere, &session, cited, group).await?;
        assert_no_link(answer.as_ref(), "a space the credential does not reach");

        running.shutdown().await;
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("no link outside the reader's read role and space");
}

/// A store with no public endpoint signs no link: the stock host neither
/// lists nor answers `core_read_url`.
#[tokio::test]
#[ignore = "needs the S3 lane: set PROXIIMA_S3_*"]
async fn no_link_without_a_public_endpoint() {
    let stack = Stack::new().await;
    let result: TestResult = async {
        let (running, base) = boot_s3(&stack, false).await?;
        let client = reqwest::Client::new();
        let group = stack.new_group().await?;
        let cited = upload_into(&stack, &running, group).await?;
        let reader = stack.idp.bearer_for_owner(FORWARDER_SUB, group)?;
        let session = open_session(&client, &base, &reader, Some(&group_key(group))).await?;
        let listed = mcp_rpc(
            &client,
            &base,
            &reader,
            &session,
            "tools/list",
            &json!({}),
            &[],
        )
        .await?;
        assert!(
            !listed.to_string().contains(READ_URL),
            "listed without a public endpoint: {listed}"
        );
        let answer = ask(&client, &base, &reader, &session, cited, group).await?;
        assert_no_link(answer.as_ref(), "a store without a public endpoint");
        running.shutdown().await;
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("no link without a public endpoint");
}

/// Revocation between issuance and fetch, as `Proxiima.Citations.signedLinkSeconds`
/// rules it: a member removed from the Group gets no new link, and the link
/// issued before the removal still reads the file until it expires, because
/// a signed link is a bearer for its lifetime.
#[tokio::test]
#[ignore = "needs the S3 lane: set PROXIIMA_S3_*"]
async fn a_revoked_reader_gets_no_new_link_and_the_issued_one_lasts_until_it_expires() {
    let stack = Stack::new().await;
    let result: TestResult = async {
        let (running, base) = boot_s3(&stack, true).await?;
        let client = reqwest::Client::new();
        let group = stack.new_group().await?;
        let cited = upload_into(&stack, &running, group).await?;
        stack.register_person(stack.member).await?;
        let (group_id, member_owner) = (
            proxiima_core::GroupId::new(group),
            OwnerId::new(stack.member),
        );
        on_platform(&stack, async |conn| {
            proxiima_storage_pg::add_group_member(
                conn,
                group_id,
                member_owner,
                proxiima_core::Relation::Viewer,
            )
            .await
            .map(drop)
        })
        .await?;
        let member = stack.idp.bearer(MEMBER_SUB)?;
        let session = open_session(&client, &base, &member, Some(&group_key(group))).await?;
        let answer = ask(&client, &base, &member, &session, cited, group).await?;
        let issued = link_of(answer.as_ref())?["read_url"]
            .as_str()
            .ok_or("read_url")?
            .to_owned();

        on_platform(&stack, async |conn| {
            proxiima_storage_pg::remove_group_member(conn, group_id, member_owner).await
        })
        .await?;

        let answer = ask(&client, &base, &member, &session, cited, group).await?;
        assert_no_link(answer.as_ref(), "a removed member");
        let outstanding = get(&issued).await?;
        assert_eq!(
            outstanding.status(),
            StatusCode::OK,
            "the issued link is a bearer until it expires"
        );
        assert_eq!(outstanding.bytes().await?.as_ref(), FILE);

        running.shutdown().await;
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("revocation between issuance and fetch");
}
