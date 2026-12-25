//! The stock host's owner content routes: `GET /owner/content` and
//! `POST /owner/content-erase` under `"vouch": "owner-content"`.

use proxiima::host::{OWNER_CONTENT_ERASE_PATH, OWNER_CONTENT_PATH};
use proxiima::{
    AccessCeiling, AuthPath, AuthzContext, CitationSpec, FactWrite, GoalAccess, GoalAuthorship,
    GoalCreateRequest, GoalTopologyWrite, GroupId, IdempotencyKey, OwnerId, Relation, Role,
    UPLOADED_BLOB_SCHEMA_ID, UserId,
};
use proxiima_core::SimpleTextGoalV1;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::*;

async fn owner_content_read(
    client: &reqwest::Client,
    base: &str,
    bearer: &str,
    selected: Option<Uuid>,
) -> TestResult<(StatusCode, Value)> {
    let mut request = client
        .get(format!("{base}{OWNER_CONTENT_PATH}"))
        .header("Authorization", bearer);
    if let Some(owner) = selected {
        request = request.header("X-Proxiima-Owner", owner.to_string());
    }
    let response = request.send().await?;
    let status = response.status();
    Ok((status, response.json().await.unwrap_or(Value::Null)))
}

async fn owner_content_erase_raw(
    client: &reqwest::Client,
    base: &str,
    bearer: &str,
    body: Value,
    selected: Option<Uuid>,
) -> TestResult<(StatusCode, Value)> {
    let mut request = client
        .post(format!("{base}{OWNER_CONTENT_ERASE_PATH}"))
        .header("Authorization", bearer)
        .json(&body);
    if let Some(owner) = selected {
        request = request.header("X-Proxiima-Owner", owner.to_string());
    }
    let response = request.send().await?;
    let status = response.status();
    Ok((status, response.json().await.unwrap_or(Value::Null)))
}

async fn owner_content_erase(
    client: &reqwest::Client,
    base: &str,
    bearer: &str,
    cutoff: OffsetDateTime,
    decision: &str,
    selected: Option<Uuid>,
) -> TestResult<(StatusCode, Value)> {
    let cutoff = cutoff.format(&Rfc3339)?;
    owner_content_erase_raw(
        client,
        base,
        bearer,
        json!({ "cutoff": cutoff, "decision": decision }),
        selected,
    )
    .await
}

fn decision_of(body: &Value) -> String {
    body["decision"]
        .as_str()
        .expect("decision string")
        .to_owned()
}

fn sorted_keys(body: &Value) -> Vec<String> {
    let mut keys: Vec<String> = body
        .as_object()
        .expect("json object")
        .keys()
        .cloned()
        .collect();
    keys.sort();
    keys
}

/// Write a Fact citing a file in `owner`'s space, seeding its completed
/// upload row pointing at `object_store` (or the in-memory store when `None`).
async fn seed_cited_fact(
    stack: &Stack,
    running: &RunningProxiima,
    owner: Uuid,
    key: &str,
    seed: u8,
    object_store: Option<&str>,
) -> TestResult<proxiima_core::MemoryId> {
    let default_store = proxiima_core::ObjectStoreId::memory();
    let store = object_store.unwrap_or_else(|| default_store.as_str());
    let pool = sqlx::PgPool::connect(&stack.database.admin_url()).await?;
    let existing_blob: Option<Uuid> = sqlx::query_scalar(
        "SELECT blob_id FROM proxiima_core.blob
          WHERE owner_id = $1 AND schema_id = $2 AND content_hash = $3",
    )
    .bind(owner)
    .bind(UPLOADED_BLOB_SCHEMA_ID)
    .bind(vec![seed; 32])
    .fetch_optional(&pool)
    .await?;
    if existing_blob.is_none() {
        let blob_id: Uuid = sqlx::query_scalar(
            "INSERT INTO proxiima_core.blob (owner_id, schema_id, content_hash)
             VALUES ($1, $2, $3)
             RETURNING blob_id",
        )
        .bind(owner)
        .bind(UPLOADED_BLOB_SCHEMA_ID)
        .bind(vec![seed; 32])
        .fetch_one(&pool)
        .await?;
        sqlx::query(
            "INSERT INTO proxiima_core.blob_uploads
                 (owner_id, bucket, object_store, object_key, filename, mime, expected_byte_len,
                  status, blob_id, sha256, etag, expires_at, completed_at, content_hash)
             VALUES ($1, 'bucket', $2, $3, 'cited.pdf', 'application/pdf', 1,
                     'completed', $4, $5, 'etag-1', now() + interval '1 hour', now(), $5)",
        )
        .bind(owner)
        .bind(store)
        .bind(format!("objects/{seed}-{}", Uuid::now_v7()))
        .bind(blob_id)
        .bind(vec![seed; 32])
        .execute(&pool)
        .await?;
    }
    pool.close().await;

    let owner_id = OwnerId::new(owner);
    let authz = proxiima_core::test_fixtures::authenticated_context(AuthzContext::for_subject(
        owner_id.as_user(),
        AuthPath::HostBearer,
    ));
    let payload = proxiima_core::AgentNoteV1 {
        note_id: Uuid::now_v7(),
        title: format!("Cited {key}"),
        body: format!("body {key}"),
        tags: Vec::new(),
        idempotency_key: None,
    };
    let written = running
        .host()
        .engine()
        .ingest_fact(
            &authz,
            FactWrite::new(owner_id, "content-route-test", &payload)
                .citation(CitationSpec::v1(UPLOADED_BLOB_SCHEMA_ID, [seed; 32])),
        )
        .await?;
    Ok(written.memory_id)
}

/// Create a Goal in `owner`'s own space.
async fn seed_goal(
    running: &RunningProxiima,
    owner: Uuid,
    request_id: &str,
) -> TestResult<proxiima_core::GoalHandle> {
    let owner_id = OwnerId::new(owner);
    let authz = proxiima_core::test_fixtures::authenticated_context(AuthzContext::for_subject(
        owner_id.as_user(),
        AuthPath::HostBearer,
    ));
    let outcome = running
        .host()
        .engine()
        .create_goal(
            &authz,
            GoalCreateRequest {
                owner: owner_id,
                topology: GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new())?,
                title: format!("Goal {request_id}"),
                text: format!("Goal body {request_id}"),
                payload: SimpleTextGoalV1 {},
                request_id: IdempotencyKey::new(request_id)?,
                authorship: GoalAuthorship::User,
                author_self_perspective_id: None,
            },
        )
        .await?;
    Ok(outcome.goal_handle)
}

/// Strictly separate writes before and after a decision cutoff: `UUIDv7`
/// timestamps have millisecond resolution, and the cutoff's own millisecond
/// counts as after it.
async fn cutoff_now() -> OffsetDateTime {
    tokio::time::sleep(Duration::from_millis(5)).await;
    let cutoff = OffsetDateTime::now_utc();
    tokio::time::sleep(Duration::from_millis(5)).await;
    cutoff
}

/// Count -> erase -> recount zero with the person, memberships, group note,
/// grants and retention intact; another owner in the same store is untouched
/// and not counted; repeating the same cutoff is idempotent.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn the_owner_content_routes_count_erase_and_keep_the_person() {
    let stack = Stack::new().await;
    migrated_app::migrate_app::<(SpiiceHost, proxiima_example::ExampleSpiice)>(
        stack.database.platform_url(),
    )
    .await;
    let result: TestResult = async {
        let (running, base) = stack
            .boot_app::<(SpiiceHost, proxiima_example::ExampleSpiice)>(&[])
            .await?;
        let client = reqwest::Client::new();
        let person = stack.new_person().await?;
        let other = stack.new_person().await?;
        let group = stack.new_group().await?;

        // Seed person's own content: spiice note + two distinct Facts citing the
        // SAME blob (proving distinct `cited_files` == 1 while `memories` += 2)
        // + one forgotten Fact (proving forgotten versions are counted and erased)
        // + one Goal.
        let own_spiice = own_note(&stack, &running, person).await?;
        let own_cited = seed_cited_fact(&stack, &running, person, "p1", 11, None).await?;
        let own_cited_same_blob =
            seed_cited_fact(&stack, &running, person, "p1-repeat", 11, None).await?;
        let person_authz = proxiima_core::test_fixtures::authenticated_context(
            AuthzContext::for_subject(UserId::new(person), AuthPath::HostBearer),
        );
        let own_forgotten = running
            .host()
            .engine()
            .ingest_fact(
                &person_authz,
                FactWrite::new(
                    OwnerId::new(person),
                    "content-route-test",
                    &proxiima_core::AgentNoteV1 {
                        note_id: Uuid::now_v7(),
                        title: "Forgotten note".into(),
                        body: "forgotten versions still count and erase".into(),
                        tags: Vec::new(),
                        idempotency_key: None,
                    },
                ),
            )
            .await?
            .memory_id;
        running
            .host()
            .engine()
            .forget_memory_in_its_space(&person_authz, own_forgotten)
            .await?;
        let _own_goal = seed_goal(&running, person, "person-own-goal").await?;

        // Seed person's group membership, a note person wrote into the group,
        // a Goal grant held in the group, and a retention row.
        let pool = sqlx::PgPool::connect(stack.database.platform_url()).await?;
        let mut tx = pool.begin().await?;
        sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
            .execute(&mut *tx)
            .await?;
        proxiima_storage_pg::add_group_member(
            &mut tx,
            GroupId::new(group),
            OwnerId::new(person),
            Relation::Editor,
        )
        .await?;
        tx.commit().await?;
        pool.close().await;

        let group_owner = OwnerId::new(group);
        let group_authz = proxiima_core::test_fixtures::authenticated_context(
            AuthzContext::for_subject_with_role(
                UserId::new(person),
                [(group_owner, Role::admin())],
                AuthPath::HostBearer,
            ),
        );
        let group_note = running
            .host()
            .engine()
            .ingest_fact(
                &group_authz,
                FactWrite::new(
                    group_owner,
                    "group-space",
                    &proxiima_core::AgentNoteV1 {
                        note_id: Uuid::now_v7(),
                        title: "Group note".into(),
                        body: "stays with the group".into(),
                        tags: Vec::new(),
                        idempotency_key: None,
                    },
                ),
            )
            .await?
            .memory_id;
        let group_goal = running
            .host()
            .engine()
            .create_goal(
                &group_authz,
                GoalCreateRequest {
                    owner: group_owner,
                    topology: GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new())?,
                    title: "Group goal".into(),
                    text: "Group goal body".into(),
                    payload: SimpleTextGoalV1 {},
                    request_id: IdempotencyKey::new("group-goal-1")?,
                    authorship: GoalAuthorship::User,
                    author_self_perspective_id: None,
                },
            )
            .await?
            .goal_handle;

        let admin_pool = sqlx::PgPool::connect(&stack.database.admin_url()).await?;
        let reader =
            Role::new(AccessCeiling::Fact, AccessCeiling::None)?.with_goals(GoalAccess::Reads);
        proxiima_storage_pg::test_fixtures::insert_goal_grant(
            &admin_pool,
            group_goal.into_inner(),
            person,
            person,
            reader,
        )
        .await?;
        sqlx::query(
            "INSERT INTO proxiima_core.retention (owner_id, schema_id, keep_days)
             VALUES ($1, 'example/note-v1', 30)",
        )
        .bind(person)
        .execute(&admin_pool)
        .await?;

        // Seed another owner in the same store (must not be counted or erased).
        let other_cited = seed_cited_fact(&stack, &running, other, "o1", 22, None).await?;
        let _other_goal = seed_goal(&running, other, "other-own-goal").await?;

        let cutoff = cutoff_now().await;
        let person_bearer = stack.idp.bearer_content(person, &[])?;
        let other_bearer = stack.idp.bearer_content(other, &[])?;

        // 1. Read counts before erase: exact 4 fields (including opaque
        //    `decision`), isolated per owner, counting forgotten versions and
        //    distinct cited files.
        let (status, body) = owner_content_read(&client, &base, &person_bearer, None).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            sorted_keys(&body),
            vec!["cited_files", "decision", "memories", "owner", "sentences"]
        );
        assert_eq!(body["owner"], person.to_string());
        assert_eq!(
            body["memories"], 5,
            "spiice note + 2 cited facts + forgotten fact + goal: {body}"
        );
        assert_eq!(
            body["cited_files"], 1,
            "two memories citing the same blob count as one distinct cited file: {body}"
        );
        let person_decision = decision_of(&body);
        assert!(!person_decision.is_empty());

        let (status, body) = owner_content_read(&client, &base, &other_bearer, None).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["memories"], 2, "other cited fact + goal: {body}");
        assert_eq!(body["cited_files"], 1, "{body}");

        // 2. Content erase removes own-space memories, goals and cited files.
        let (status, body) = owner_content_erase(
            &client,
            &base,
            &person_bearer,
            cutoff,
            &person_decision,
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            sorted_keys(&body),
            vec!["cutoff", "objects_pending", "outcome", "owner"]
        );
        assert_eq!(body["owner"], person.to_string());
        assert_eq!(body["outcome"], "erased");
        assert_eq!(body["objects_pending"], false);

        assert!(!present(&stack, own_spiice).await?, "own spiice note gone");
        assert!(!present(&stack, own_cited).await?, "own cited fact gone");
        assert!(
            !present(&stack, own_cited_same_blob).await?,
            "second cited fact gone"
        );
        assert!(
            !present(&stack, own_forgotten).await?,
            "forgotten fact gone"
        );
        assert!(present(&stack, group_note).await?, "group note survives");
        assert!(present(&stack, other_cited).await?, "other owner survives");

        // 3. Recount reaches zero immediately after erase.
        let (status, body) = owner_content_read(&client, &base, &person_bearer, None).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["memories"], 0, "{body}");
        assert_eq!(body["cited_files"], 0, "{body}");

        // 4. Identical-body retry is idempotent and leaves everything untouched.
        let (status, body) = owner_content_erase(
            &client,
            &base,
            &person_bearer,
            cutoff,
            &person_decision,
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "identical retry: {body}");
        assert_eq!(body["outcome"], "erased");
        assert_eq!(body["objects_pending"], false);

        // 5. Person stays registered, not removed, keeps membership, grant, retention.
        let (registered, removed, memberships, grants, retentions): (bool, bool, i64, i64, i64) =
            sqlx::query_as(
                "SELECT
                     EXISTS (SELECT 1 FROM proxiima_core.owners WHERE owner_id = $1),
                     EXISTS (SELECT 1 FROM proxiima_core.removed_owners WHERE owner_id = $1),
                     (SELECT count(*) FROM proxiima_core.group_memberships WHERE member_user_id = $1),
                     (SELECT count(*) FROM proxiima_core.goal_access_grant WHERE subject_id = $1),
                     (SELECT count(*) FROM proxiima_core.retention WHERE owner_id = $1)",
            )
            .bind(person)
            .fetch_one(&admin_pool)
            .await?;
        assert!(registered, "owner row kept");
        assert!(!removed, "person is never marked removed");
        assert_eq!(memberships, 1, "group membership kept");
        assert_eq!(grants, 1, "goal grant kept");
        assert_eq!(retentions, 1, "retention row kept");
        admin_pool.close().await;

        // 6. Person can write again, and other owner's counts are unchanged.
        let rewritten = own_note(&stack, &running, person).await?;
        assert!(present(&stack, rewritten).await?);
        let (status, body) = owner_content_read(&client, &base, &person_bearer, None).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["memories"], 1, "{body}");
        assert_eq!(body["cited_files"], 0, "{body}");

        let (status, body) = owner_content_read(&client, &base, &other_bearer, None).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["memories"], 2, "other owner untouched: {body}");
        assert_eq!(body["cited_files"], 1, "other owner files untouched: {body}");

        running.shutdown().await;
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("owner content routes lifecycle");
}

/// Logical content read semantics and purge debt reporting:
/// - An unseen owner answers 200 `{owner, memories: 0, cited_files: 0, sentences: 0, decision}`,
///   never 404.
/// - Counts are logical: memories and `cited_files` are 0 right after `"erased"`
///   even while `objects_pending` is true; purge debt and uncited uploads are
///   never counted as `cited_files`, and `GET /owner/content` has no extra fields.
/// - A store holding only Goals counts memories > 0, and 0 after erase.
/// - `written_after_cutoff` and `moved_since_decision` report real
///   `objects_pending == true` when external purge debt exists.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn the_owner_content_read_handles_unseen_owners_goals_only_and_pending_purge_debt() {
    let stack = Stack::new().await;
    let result: TestResult = async {
        let (running, base) = stack.boot(&[]).await?;
        let client = reqwest::Client::new();

        // Unseen owner -> 200 with zeros and a decision token, never 404; erase keeps them unremoved.
        let stranger = Uuid::now_v7();
        let stranger_bearer = stack.idp.bearer_content(stranger, &[])?;
        let (status, body) = owner_content_read(&client, &base, &stranger_bearer, None).await?;
        assert_eq!(status, StatusCode::OK, "unseen owner read: {body}");
        assert_eq!(
            sorted_keys(&body),
            vec!["cited_files", "decision", "memories", "owner", "sentences"]
        );
        assert_eq!(body["owner"], stranger.to_string());
        assert_eq!(body["memories"], 0);
        assert_eq!(body["cited_files"], 0);
        let stranger_decision = decision_of(&body);

        let cutoff = cutoff_now().await;
        let (status, body) = owner_content_erase(
            &client,
            &base,
            &stranger_bearer,
            cutoff,
            &stranger_decision,
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "unseen owner erase: {body}");
        assert_eq!(body["outcome"], "erased");
        assert_eq!(body["objects_pending"], false);
        stack
            .register_person(stranger)
            .await
            .expect("unseen owner was not marked removed");

        // Goals-only person counts memories > 0 and reaches 0 after erase.
        let goals_only = stack.new_person().await?;
        let _goal = seed_goal(&running, goals_only, "goals-only-1").await?;
        let goals_bearer = stack.idp.bearer_content(goals_only, &[])?;

        let (status, body) = owner_content_read(&client, &base, &goals_bearer, None).await?;
        assert_eq!(status, StatusCode::OK, "goals-only read: {body}");
        assert_eq!(
            body["memories"], 1,
            "store holding only Goals must count > 0"
        );
        assert_eq!(body["cited_files"], 0);
        let goals_decision = decision_of(&body);

        let cutoff = cutoff_now().await;
        let (status, body) =
            owner_content_erase(&client, &base, &goals_bearer, cutoff, &goals_decision, None)
                .await?;
        assert_eq!(status, StatusCode::OK, "goals-only erase: {body}");
        assert_eq!(body["outcome"], "erased");

        let (status, body) = owner_content_read(&client, &base, &goals_bearer, None).await?;
        assert_eq!(status, StatusCode::OK, "goals-only recount: {body}");
        assert_eq!(body["memories"], 0);
        assert_eq!(body["cited_files"], 0);

        // Cited file with pending external purge debt (unconfigured S3 store id)
        // leaves objects_pending == true while logical counts drop to 0; an
        // uncited staged upload is not counted as a cited file either.
        let debt_person = stack.new_person().await?;
        let _cited = seed_cited_fact(
            &stack,
            &running,
            debt_person,
            "debt",
            33,
            Some("s3:aws/bucket"),
        )
        .await?;
        let admin_pool = sqlx::PgPool::connect(&stack.database.admin_url()).await?;
        sqlx::query(
            "INSERT INTO proxiima_core.blob_uploads
                 (owner_id, bucket, object_store, object_key, filename, mime, expected_byte_len,
                  status, blob_id, sha256, expires_at)
             VALUES ($1, 'bucket', 's3:aws/bucket', 'pending/uncited', 'staged.pdf',
                     'application/pdf', 1, 'pending', NULL, NULL, now() + interval '1 hour')",
        )
        .bind(debt_person)
        .execute(&admin_pool)
        .await?;
        admin_pool.close().await;

        let debt_bearer = stack.idp.bearer_content(debt_person, &[])?;
        let (status, body) = owner_content_read(&client, &base, &debt_bearer, None).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["memories"], 1);
        assert_eq!(
            body["cited_files"], 1,
            "only cited files are counted, not uncited uploads"
        );
        let debt_decision = decision_of(&body);

        let cutoff = cutoff_now().await;
        let (status, body) =
            owner_content_erase(&client, &base, &debt_bearer, cutoff, &debt_decision, None).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["outcome"], "erased");
        assert_eq!(
            body["objects_pending"], true,
            "external purge debt stays pending without S3"
        );

        let (status, body) = owner_content_read(&client, &base, &debt_bearer, None).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            sorted_keys(&body),
            vec!["cited_files", "decision", "memories", "owner", "sentences"]
        );
        assert_eq!(
            body["memories"], 0,
            "logical memories == 0 while purge pending"
        );
        assert_eq!(
            body["cited_files"], 0,
            "logical cited_files == 0 while objects_pending is true"
        );

        // Retry with identical body still observes objects_pending == true while debt exists.
        let (status, body) =
            owner_content_erase(&client, &base, &debt_bearer, cutoff, &debt_decision, None).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["outcome"], "erased");
        assert_eq!(body["objects_pending"], true);

        // A refusal (`written_after_cutoff`) while external purge debt still
        // exists reports `objects_pending == true`, not false.
        seed_goal(&running, debt_person, "returned-after-debt").await?;
        let (status, body) =
            owner_content_erase(&client, &base, &debt_bearer, cutoff, &debt_decision, None).await?;
        assert_eq!(status, StatusCode::OK, "refusal with pending debt: {body}");
        assert_eq!(body["outcome"], "written_after_cutoff");
        assert_eq!(
            body["objects_pending"], true,
            "written_after_cutoff must report real pending purge debt: {body}"
        );

        // `moved_since_decision` while purge debt exists also reports
        // `objects_pending == true`.
        let moved_debt_person = stack.new_person().await?;
        let moved_debt_group = stack.new_group().await?;
        let pool = sqlx::PgPool::connect(stack.database.platform_url()).await?;
        let mut tx = pool.begin().await?;
        sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
            .execute(&mut *tx)
            .await?;
        proxiima_storage_pg::add_group_member(
            &mut tx,
            GroupId::new(moved_debt_group),
            OwnerId::new(moved_debt_person),
            Relation::Admin,
        )
        .await?;
        tx.commit().await?;
        pool.close().await;
        let _debt_cited = seed_cited_fact(
            &stack,
            &running,
            moved_debt_person,
            "moved-debt",
            34,
            Some("s3:aws/bucket"),
        )
        .await?;
        let md_group_owner = OwnerId::new(moved_debt_group);
        let md_group_admin = proxiima_core::test_fixtures::authenticated_context(
            AuthzContext::for_subject_with_role(
                UserId::new(moved_debt_person),
                [(md_group_owner, Role::admin())],
                AuthPath::HostBearer,
            ),
        );
        let _md_group_note = running
            .host()
            .engine()
            .ingest_fact(
                &md_group_admin,
                FactWrite::new(
                    md_group_owner,
                    "group-before-debt-cutoff",
                    &proxiima_core::AgentNoteV1 {
                        note_id: Uuid::now_v7(),
                        title: "Pre-cutoff group".into(),
                        body: "moves in after erase".into(),
                        tags: Vec::new(),
                        idempotency_key: None,
                    },
                ),
            )
            .await?;
        let md_bearer = stack.idp.bearer_content(moved_debt_person, &[])?;
        let (status, read_body) = owner_content_read(&client, &base, &md_bearer, None).await?;
        assert_eq!(status, StatusCode::OK, "{read_body}");
        let md_decision = decision_of(&read_body);
        let md_cutoff = cutoff_now().await;
        let (status, body) =
            owner_content_erase(&client, &base, &md_bearer, md_cutoff, &md_decision, None).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["outcome"], "erased");
        assert_eq!(body["objects_pending"], true);
        running
            .host()
            .engine()
            .move_group_to_personal(&md_group_admin, GroupId::new(moved_debt_group))
            .await?;
        let (status, body) =
            owner_content_erase(&client, &base, &md_bearer, md_cutoff, &md_decision, None).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["outcome"], "moved_since_decision");
        assert_eq!(
            body["objects_pending"], true,
            "moved_since_decision must report real pending purge debt: {body}"
        );

        running.shutdown().await;
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("unseen, goals-only, and pending purge debt rules");
}

/// Cutoff validation, write-after-cutoff refusal, and reboot retry safety:
/// - A cutoff ahead of the store clock (1 minute in the future) answers `400`
///   and erases nothing.
/// - A write after cutoff answers 200 `"written_after_cutoff"`, erases nothing,
///   and the count stays > 0.
/// - A lost-reply retry after a new write answers `"written_after_cutoff"` and
///   preserves the new write.
/// - A lost-reply retry resending the identical `(cutoff, decision)` body
///   after an older group series moved into the person's space AND a full host
///   reboot answers 200 `"moved_since_decision"` and preserves the moved-in
///   series.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn the_owner_content_erase_refuses_writes_after_cutoff_and_moved_series_on_retry() {
    let stack = Stack::new().await;
    migrated_app::migrate_app::<(SpiiceHost, proxiima_example::ExampleSpiice)>(
        stack.database.platform_url(),
    )
    .await;
    let result: TestResult = async {
        let (running, base) = stack
            .boot_app::<(SpiiceHost, proxiima_example::ExampleSpiice)>(&[])
            .await?;
        let client = reqwest::Client::new();

        // Cutoff 1 minute ahead of store clock -> 400, nothing erased.
        let future_person = stack.new_person().await?;
        let future_note = own_note(&stack, &running, future_person).await?;
        let future_bearer = stack.idp.bearer_content(future_person, &[])?;
        let (status, read_body) = owner_content_read(&client, &base, &future_bearer, None).await?;
        assert_eq!(status, StatusCode::OK, "{read_body}");
        let future_decision = decision_of(&read_body);
        let future_cutoff = OffsetDateTime::now_utc() + time::Duration::minutes(1);
        let (status, body) = owner_content_erase(
            &client,
            &base,
            &future_bearer,
            future_cutoff,
            &future_decision,
            None,
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "future cutoff must be refused with 400: {body}"
        );
        assert!(
            present(&stack, future_note).await?,
            "future cutoff erased nothing"
        );
        let (status, body) = owner_content_read(&client, &base, &future_bearer, None).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["memories"], 1);

        // Write before cutoff + write after cutoff -> refused, nothing erased.
        let active = stack.new_person().await?;
        let before_t = own_note(&stack, &running, active).await?;
        let active_bearer = stack.idp.bearer_content(active, &[])?;
        let (status, read_body) = owner_content_read(&client, &base, &active_bearer, None).await?;
        assert_eq!(status, StatusCode::OK, "{read_body}");
        let active_decision = decision_of(&read_body);
        let cutoff = cutoff_now().await;
        let after_t = own_note(&stack, &running, active).await?;

        let (status, body) = owner_content_erase(
            &client,
            &base,
            &active_bearer,
            cutoff,
            &active_decision,
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["outcome"], "written_after_cutoff");
        assert_eq!(body["objects_pending"], false);
        assert!(present(&stack, before_t).await?, "earlier note stays");
        assert!(present(&stack, after_t).await?, "later note stays");

        let (status, body) = owner_content_read(&client, &base, &active_bearer, None).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["memories"], 2, "count stays > 0 after refusal: {body}");

        // Lost-reply retry after a returning write preserves the new write.
        let returning = stack.new_person().await?;
        let _old = own_note(&stack, &running, returning).await?;
        let returning_bearer = stack.idp.bearer_content(returning, &[])?;
        let (status, read_body) =
            owner_content_read(&client, &base, &returning_bearer, None).await?;
        assert_eq!(status, StatusCode::OK, "{read_body}");
        let returning_decision = decision_of(&read_body);
        let cutoff = cutoff_now().await;

        let (status, body) = owner_content_erase(
            &client,
            &base,
            &returning_bearer,
            cutoff,
            &returning_decision,
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["outcome"], "erased");

        let returned_t = own_note(&stack, &running, returning).await?;
        let (status, body) = owner_content_erase(
            &client,
            &base,
            &returning_bearer,
            cutoff,
            &returning_decision,
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "retry after new write: {body}");
        assert_eq!(body["outcome"], "written_after_cutoff");
        assert_eq!(body["objects_pending"], false);
        assert!(present(&stack, returned_t).await?, "new write survives");
        let (status, body) = owner_content_read(&client, &base, &returning_bearer, None).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["memories"], 1);

        // Lost-reply retry after an older group series moved in resends the
        // identical `(cutoff, decision)` body across a host reboot, answers
        // "moved_since_decision", and preserves the moved-in series.
        let receiver = stack.new_person().await?;
        let group = stack.new_group().await?;
        let pool = sqlx::PgPool::connect(stack.database.platform_url()).await?;
        let mut tx = pool.begin().await?;
        sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
            .execute(&mut *tx)
            .await?;
        proxiima_storage_pg::add_group_member(
            &mut tx,
            GroupId::new(group),
            OwnerId::new(receiver),
            Relation::Admin,
        )
        .await?;
        tx.commit().await?;
        pool.close().await;
        let _initial = own_note(&stack, &running, receiver).await?;
        let group_owner = OwnerId::new(group);
        let group_admin = proxiima_core::test_fixtures::authenticated_context(
            AuthzContext::for_subject_with_role(
                UserId::new(receiver),
                [(group_owner, Role::admin())],
                AuthPath::HostBearer,
            ),
        );
        let moved_t = running
            .host()
            .engine()
            .ingest_fact(
                &group_admin,
                FactWrite::new(
                    group_owner,
                    "group-before-cutoff",
                    &proxiima_core::AgentNoteV1 {
                        note_id: Uuid::now_v7(),
                        title: "Older".into(),
                        body: "admitted before cutoff".into(),
                        tags: Vec::new(),
                        idempotency_key: None,
                    },
                ),
            )
            .await?
            .memory_id;

        let receiver_bearer = stack.idp.bearer_content(receiver, &[])?;
        let (status, read_body) =
            owner_content_read(&client, &base, &receiver_bearer, None).await?;
        assert_eq!(status, StatusCode::OK, "{read_body}");
        let receiver_decision = decision_of(&read_body);
        let cutoff = cutoff_now().await;
        let (status, body) = owner_content_erase(
            &client,
            &base,
            &receiver_bearer,
            cutoff,
            &receiver_decision,
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "initial erase: {body}");
        assert_eq!(body["outcome"], "erased");

        // Move the older group series into receiver's personal space.
        let moved = running
            .host()
            .engine()
            .move_group_to_personal(&group_admin, GroupId::new(group))
            .await?;
        assert_eq!(moved.moved, 1);

        // Shut down and reboot the host before the identical-body retry.
        running.shutdown().await;
        let (running, base) = stack
            .boot_app::<(SpiiceHost, proxiima_example::ExampleSpiice)>(&[])
            .await?;

        // Identical `(cutoff, decision)` retry on the rebooted host refuses and preserves it.
        let (status, body) = owner_content_erase(
            &client,
            &base,
            &receiver_bearer,
            cutoff,
            &receiver_decision,
            None,
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::OK,
            "retry after reboot and move: {body}"
        );
        assert_eq!(body["outcome"], "moved_since_decision");
        assert_eq!(body["objects_pending"], false);
        assert!(
            present(&stack, moved_t).await?,
            "moved-in series survives reboot"
        );
        let (status, body) = owner_content_read(&client, &base, &receiver_bearer, None).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["memories"], 1);

        running.shutdown().await;
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("cutoff and moved-series retry safety");
}

/// Multi-replica, overlapping-duplicate, stale-decision, and uncommitted-move
/// safety:
/// - Two independent hosts against one database: Host A commits an erase with
///   `(cutoff, decision)`, a pre-cutoff group series moves in, and Host B
///   refuses the identical retry (`moved_since_decision`) while preserving the
///   series; a fresh `GET /owner/content` issues a new decision and a fresh
///   erase then removes it.
/// - Two overlapping identical requests racing with a pre-cutoff group move:
///   neither fails with 5xx, and the moved-in series survives in every
///   interleaving.
/// - A stale decision issued before a pre-cutoff series moves in (leaving
///   `authority_generation = 1`) answers `moved_since_decision` and erases
///   nothing.
/// - An uncommitted group move holding the exclusive owner fence while
///   `GET /owner/content` reads zero counts and `POST /owner/content-erase`
///   blocks on the fence: once the move commits, the waiting erase sees the
///   advanced move count, answers `moved_since_decision` with no retry, and
///   preserves the newly committed series.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn the_owner_content_erase_preserves_moved_series_across_replicas_and_overlapping_retries() {
    let stack = Stack::new().await;
    migrated_app::migrate_app::<(SpiiceHost, proxiima_example::ExampleSpiice)>(
        stack.database.platform_url(),
    )
    .await;
    let result: TestResult = async {
        let (host_a, base_a) = stack
            .boot_app::<(SpiiceHost, proxiima_example::ExampleSpiice)>(&[])
            .await?;
        let (host_b, base_b) = stack
            .boot_app::<(SpiiceHost, proxiima_example::ExampleSpiice)>(&[])
            .await?;
        let client = reqwest::Client::new();

        // 1. Two hosts against one database.
        let person = stack.new_person().await?;
        let group = stack.new_group().await?;
        let pool = sqlx::PgPool::connect(stack.database.platform_url()).await?;
        let mut tx = pool.begin().await?;
        sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
            .execute(&mut *tx)
            .await?;
        proxiima_storage_pg::add_group_member(
            &mut tx,
            GroupId::new(group),
            OwnerId::new(person),
            Relation::Admin,
        )
        .await?;
        tx.commit().await?;

        let _initial = own_note(&stack, &host_a, person).await?;
        let group_owner = OwnerId::new(group);
        let group_admin = proxiima_core::test_fixtures::authenticated_context(
            AuthzContext::for_subject_with_role(
                UserId::new(person),
                [(group_owner, Role::admin())],
                AuthPath::HostBearer,
            ),
        );
        let moved_t = host_a
            .host()
            .engine()
            .ingest_fact(
                &group_admin,
                FactWrite::new(
                    group_owner,
                    "replica-group-before-cutoff",
                    &proxiima_core::AgentNoteV1 {
                        note_id: Uuid::now_v7(),
                        title: "Pre-cutoff replica note".into(),
                        body: "must survive retry on replica B".into(),
                        tags: Vec::new(),
                        idempotency_key: None,
                    },
                ),
            )
            .await?
            .memory_id;

        let bearer = stack.idp.bearer_content(person, &[])?;
        let (status, read_body) = owner_content_read(&client, &base_a, &bearer, None).await?;
        assert_eq!(status, StatusCode::OK, "{read_body}");
        let decision = decision_of(&read_body);
        let cutoff = cutoff_now().await;

        // Host A commits the initial erase.
        let (status, body) =
            owner_content_erase(&client, &base_a, &bearer, cutoff, &decision, None).await?;
        assert_eq!(status, StatusCode::OK, "host A erase: {body}");
        assert_eq!(body["outcome"], "erased");

        // Pre-cutoff group series moves into person's personal space.
        let moved = host_a
            .host()
            .engine()
            .move_group_to_personal(&group_admin, GroupId::new(group))
            .await?;
        assert_eq!(moved.moved, 1);

        // Host B (second replica, zero shared in-process state) receives the identical retry.
        let (status, body) =
            owner_content_erase(&client, &base_b, &bearer, cutoff, &decision, None).await?;
        assert_eq!(status, StatusCode::OK, "host B retry: {body}");
        assert_eq!(body["outcome"], "moved_since_decision");
        assert!(
            present(&stack, moved_t).await?,
            "moved series survives replica B retry"
        );
        let (status, body) = owner_content_read(&client, &base_b, &bearer, None).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["memories"], 1);
        let fresh_decision = decision_of(&body);
        assert_ne!(fresh_decision, decision, "move advanced the decision token");

        // A fresh post-move decision and cutoff erase the moved series cleanly.
        let fresh_cutoff = cutoff_now().await;
        let (status, body) = owner_content_erase(
            &client,
            &base_b,
            &bearer,
            fresh_cutoff,
            &fresh_decision,
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "fresh cutoff erase: {body}");
        assert_eq!(body["outcome"], "erased");
        assert!(
            !present(&stack, moved_t).await?,
            "fresh cutoff erases moved series"
        );
        let (status, body) = owner_content_read(&client, &base_b, &bearer, None).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["memories"], 0);

        // 2. Two overlapping identical requests racing with a pre-cutoff move.
        let overlap_person = stack.new_person().await?;
        let overlap_group = stack.new_group().await?;
        let mut tx = pool.begin().await?;
        sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
            .execute(&mut *tx)
            .await?;
        proxiima_storage_pg::add_group_member(
            &mut tx,
            GroupId::new(overlap_group),
            OwnerId::new(overlap_person),
            Relation::Admin,
        )
        .await?;
        tx.commit().await?;

        let overlap_own = own_note(&stack, &host_a, overlap_person).await?;
        let ov_group_owner = OwnerId::new(overlap_group);
        let ov_group_admin = proxiima_core::test_fixtures::authenticated_context(
            AuthzContext::for_subject_with_role(
                UserId::new(overlap_person),
                [(ov_group_owner, Role::admin())],
                AuthPath::HostBearer,
            ),
        );
        let overlap_moved_t = host_a
            .host()
            .engine()
            .ingest_fact(
                &ov_group_admin,
                FactWrite::new(
                    ov_group_owner,
                    "overlap-group-before-cutoff",
                    &proxiima_core::AgentNoteV1 {
                        note_id: Uuid::now_v7(),
                        title: "Pre-cutoff overlap note".into(),
                        body: "must survive overlapping retries".into(),
                        tags: Vec::new(),
                        idempotency_key: None,
                    },
                ),
            )
            .await?
            .memory_id;

        let ov_bearer = stack.idp.bearer_content(overlap_person, &[])?;
        let (status, read_body) = owner_content_read(&client, &base_a, &ov_bearer, None).await?;
        assert_eq!(status, StatusCode::OK, "{read_body}");
        let ov_decision = decision_of(&read_body);
        let ov_cutoff = cutoff_now().await;

        let (res_a, res_b, moved_res) = tokio::join!(
            owner_content_erase(&client, &base_a, &ov_bearer, ov_cutoff, &ov_decision, None),
            owner_content_erase(&client, &base_b, &ov_bearer, ov_cutoff, &ov_decision, None),
            host_a
                .host()
                .engine()
                .move_group_to_personal(&ov_group_admin, GroupId::new(overlap_group)),
        );
        let (status_a, body_a) = res_a?;
        let (status_b, body_b) = res_b?;
        let moved_counts = moved_res?;
        assert_eq!(moved_counts.moved, 1);
        assert_eq!(status_a, StatusCode::OK, "overlap A: {body_a}");
        assert_eq!(status_b, StatusCode::OK, "overlap B: {body_b}");
        let outcome_a = body_a["outcome"].as_str().expect("outcome string");
        let outcome_b = body_b["outcome"].as_str().expect("outcome string");
        for (label, outcome, body) in [("A", outcome_a, &body_a), ("B", outcome_b, &body_b)] {
            assert!(
                matches!(outcome, "erased" | "moved_since_decision"),
                "unexpected outcome {label}: {body}"
            );
        }
        assert!(
            present(&stack, overlap_moved_t).await?,
            "pre-cutoff moved series must survive overlapping identical retries"
        );
        let any_erased = outcome_a == "erased" || outcome_b == "erased";
        let expected_memories = if any_erased { 1 } else { 2 };
        assert_eq!(
            present(&stack, overlap_own).await?,
            !any_erased,
            "own note survives iff neither overlapping erase ran before the move committed (outcomes: {outcome_a}, {outcome_b})"
        );
        let (status, body) = owner_content_read(&client, &base_a, &ov_bearer, None).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["memories"], expected_memories,
            "expected {expected_memories} surviving memories for outcomes ({outcome_a}, {outcome_b}): {body}"
        );

        // 3. Stale decision issued before a pre-cutoff series moves in
        // (leaving `authority_generation = 1`) erases nothing.
        let stale_person = stack.new_person().await?;
        let stale_group = stack.new_group().await?;
        let mut tx = pool.begin().await?;
        sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
            .execute(&mut *tx)
            .await?;
        proxiima_storage_pg::add_group_member(
            &mut tx,
            GroupId::new(stale_group),
            OwnerId::new(stale_person),
            Relation::Admin,
        )
        .await?;
        tx.commit().await?;
        let stale_own = own_note(&stack, &host_a, stale_person).await?;
        let stale_group_owner = OwnerId::new(stale_group);
        let stale_group_admin = proxiima_core::test_fixtures::authenticated_context(
            AuthzContext::for_subject_with_role(
                UserId::new(stale_person),
                [(stale_group_owner, Role::admin())],
                AuthPath::HostBearer,
            ),
        );
        let stale_moved_t = host_a
            .host()
            .engine()
            .ingest_fact(
                &stale_group_admin,
                FactWrite::new(
                    stale_group_owner,
                    "stale-decision-series",
                    &proxiima_core::AgentNoteV1 {
                        note_id: Uuid::now_v7(),
                        title: "Pre-cutoff moved series".into(),
                        body: "moved after decision read".into(),
                        tags: Vec::new(),
                        idempotency_key: None,
                    },
                ),
            )
            .await?
            .memory_id;
        let stale_bearer = stack.idp.bearer_content(stale_person, &[])?;
        let (status, read_body) = owner_content_read(&client, &base_a, &stale_bearer, None).await?;
        assert_eq!(status, StatusCode::OK, "{read_body}");
        assert_eq!(read_body["memories"], 1);
        let stale_decision = decision_of(&read_body);
        let stale_cutoff = cutoff_now().await;
        let moved_counts = host_a
            .host()
            .engine()
            .move_group_to_personal(&stale_group_admin, GroupId::new(stale_group))
            .await?;
        assert_eq!(moved_counts.moved, 1);
        let (status, body) = owner_content_erase(
            &client,
            &base_a,
            &stale_bearer,
            stale_cutoff,
            &stale_decision,
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "stale decision erase: {body}");
        assert_eq!(body["outcome"], "moved_since_decision");
        assert!(
            present(&stack, stale_own).await?,
            "own note stays on stale decision"
        );
        assert!(
            present(&stack, stale_moved_t).await?,
            "moved series stays on stale decision"
        );
        let (status, body) = owner_content_read(&client, &base_a, &stale_bearer, None).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["memories"], 2, "nothing erased on stale decision");

        // 4. Uncommitted prepared group move holding the exclusive owner fence
        // while `GET /owner/content` reads zero counts and
        // `POST /owner/content-erase` waits on the fence: once the move commits,
        // the erase sees the advanced move count, answers
        // `moved_since_decision` with no retry, and keeps the committed series.
        let race_person = stack.new_person().await?;
        let race_group = stack.new_group().await?;
        let mut tx = pool.begin().await?;
        sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
            .execute(&mut *tx)
            .await?;
        proxiima_storage_pg::add_group_member(
            &mut tx,
            GroupId::new(race_group),
            OwnerId::new(race_person),
            Relation::Admin,
        )
        .await?;
        tx.commit().await?;
        let race_group_owner = OwnerId::new(race_group);
        let race_group_admin = proxiima_core::test_fixtures::authenticated_context(
            AuthzContext::for_subject_with_role(
                UserId::new(race_person),
                [(race_group_owner, Role::admin())],
                AuthPath::HostBearer,
            ),
        );
        let race_moved_t = host_a
            .host()
            .engine()
            .ingest_fact(
                &race_group_admin,
                FactWrite::new(
                    race_group_owner,
                    "uncommitted-move-series",
                    &proxiima_core::AgentNoteV1 {
                        note_id: Uuid::now_v7(),
                        title: "Pre-cutoff uncommitted move".into(),
                        body: "commits while erase waits on the fence".into(),
                        tags: Vec::new(),
                        idempotency_key: None,
                    },
                ),
            )
            .await?
            .memory_id;
        tokio::time::sleep(Duration::from_millis(10)).await;
        let movement = host_a
            .host()
            .engine()
            .prepare_group_move(&race_group_admin, GroupId::new(race_group))
            .await?;
        let platform_scope = host_a.host().platform_scope_for_host();
        let mut moving = platform_scope.begin_group_move(&movement).await?;
        let moved_n = moving.move_whole_group().await?;
        assert_eq!(moved_n, 1);
        tokio::time::sleep(Duration::from_millis(40)).await;
        let race_cutoff = OffsetDateTime::now_utc();
        let race_bearer = stack.idp.bearer_content(race_person, &[])?;
        let (read_st, read_body) = owner_content_read(&client, &base_a, &race_bearer, None).await?;
        assert_eq!(read_st, StatusCode::OK, "{read_body}");
        assert_eq!(read_body["memories"], 0, "move is still uncommitted");
        let pre_commit_decision = decision_of(&read_body);
        let (erase_res, commit_res) = tokio::join!(
            owner_content_erase(
                &client,
                &base_a,
                &race_bearer,
                race_cutoff,
                &pre_commit_decision,
                None,
            ),
            async move {
                tokio::time::sleep(Duration::from_millis(40)).await;
                moving.commit_with_holder_caps().await
            }
        );
        commit_res?;
        let (race_st, race_body) = erase_res?;
        assert_eq!(
            race_st,
            StatusCode::OK,
            "uncommitted move race: {race_body}"
        );
        assert_eq!(
            race_body["outcome"], "moved_since_decision",
            "erase waking after committed move must refuse without retrying: {race_body}"
        );
        assert!(
            present(&stack, race_moved_t).await?,
            "newly committed moved series must survive"
        );
        let (status, body) = owner_content_read(&client, &base_a, &race_bearer, None).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["memories"], 1);

        pool.close().await;
        host_b.shutdown().await;
        host_a.shutdown().await;
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("multi-replica, overlapping, stale-decision and uncommitted-move safety");
}

/// Refusal of wrong vouches, unvouched forwarded calls, ordinary callers,
/// mismatched owner headers, bad tokens, group targets and malformed bodies on
/// both content routes, plus refusal of `owner-content` on `/owner/erase` and
/// `/retention/erase`.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn the_owner_content_routes_refuse_wrong_vouches_unvouched_and_ordinary_callers() {
    let stack = Stack::new().await;
    migrated_app::migrate_app::<(SpiiceHost, proxiima_example::ExampleSpiice)>(
        stack.database.platform_url(),
    )
    .await;
    let result: TestResult = async {
        let (running, base) = stack
            .boot_app::<(SpiiceHost, proxiima_example::ExampleSpiice)>(&[])
            .await?;
        let client = reqwest::Client::new();
        let person = stack.new_person().await?;
        let other = stack.new_person().await?;
        let group = stack.new_group().await?;
        let note = own_note(&stack, &running, person).await?;
        let cutoff = cutoff_now().await;
        let cutoff_str = cutoff.format(&Rfc3339)?;

        let refusals = [
            (
                "ordinary caller",
                stack.idp.bearer(MEMBER_SUB)?,
                None,
                StatusCode::FORBIDDEN,
            ),
            (
                "unvouched forwarded call",
                stack.idp.bearer_for_owner(FORWARDER_SUB, person)?,
                None,
                StatusCode::FORBIDDEN,
            ),
            (
                "owner-removal vouch with drop",
                stack.idp.bearer_removal(person, Some("drop-1"), &[])?,
                None,
                StatusCode::FORBIDDEN,
            ),
            (
                "owner-removal vouch without drop",
                stack.idp.bearer_removal(person, None, &[])?,
                None,
                StatusCode::FORBIDDEN,
            ),
            (
                "retention vouch",
                stack.idp.bearer_vouched(person, json!("retention"))?,
                None,
                StatusCode::FORBIDDEN,
            ),
            (
                "unknown vouch",
                stack.idp.bearer_vouched(person, json!("everything"))?,
                None,
                StatusCode::FORBIDDEN,
            ),
            (
                "mismatched X-Proxiima-Owner",
                stack.idp.bearer_content(person, &[])?,
                Some(other),
                StatusCode::FORBIDDEN,
            ),
            (
                "wrong audience",
                stack
                    .idp
                    .bearer_content(person, &[("aud", json!("another-store"))])?,
                None,
                StatusCode::UNAUTHORIZED,
            ),
            (
                "wrong issuer",
                stack
                    .idp
                    .bearer_content(person, &[("iss", json!("https://issuer.invalid"))])?,
                None,
                StatusCode::UNAUTHORIZED,
            ),
        ];

        let valid_bearer = stack.idp.bearer_content(person, &[])?;
        let (read_status, read_body) =
            owner_content_read(&client, &base, &valid_bearer, None).await?;
        assert_eq!(read_status, StatusCode::OK, "{read_body}");
        let decision = decision_of(&read_body);

        for (who, bearer, selected, expected) in &refusals {
            let (read_status, read_body) =
                owner_content_read(&client, &base, bearer, *selected).await?;
            assert_eq!(
                read_status, *expected,
                "GET /owner/content {who}: {read_body}"
            );

            let (erase_status, erase_body) =
                owner_content_erase(&client, &base, bearer, cutoff, &decision, *selected).await?;
            assert_eq!(
                erase_status, *expected,
                "POST /owner/content-erase {who}: {erase_body}"
            );
            assert!(present(&stack, note).await?, "{who} erased the note");
        }

        // A registered group answers 409 on GET /owner/content; on POST it
        // answers 400 when handed another owner's decision (checked at the
        // spring before storage) and 409 when given a decision bound to itself.
        let group_bearer = stack.idp.bearer_content(group, &[])?;
        let (read_status, read_body) =
            owner_content_read(&client, &base, &group_bearer, None).await?;
        assert_eq!(
            read_status,
            StatusCode::CONFLICT,
            "GET /owner/content group owner: {read_body}"
        );
        let (erase_status, erase_body) =
            owner_content_erase(&client, &base, &group_bearer, cutoff, &decision, None).await?;
        assert_eq!(
            erase_status,
            StatusCode::BAD_REQUEST,
            "POST /owner/content-erase group with person's decision: {erase_body}"
        );
        let group_decision = proxiima_core::ContentEraseDecision::for_owner(
            running.host().engine().store_number(),
            OwnerId::new(group),
            proxiima_core::OwnerMoves::for_tests(0),
        )
        .encode();
        let (erase_status, erase_body) =
            owner_content_erase(&client, &base, &group_bearer, cutoff, &group_decision, None)
                .await?;
        assert_eq!(
            erase_status,
            StatusCode::CONFLICT,
            "POST /owner/content-erase group owner: {erase_body}"
        );
        assert!(present(&stack, note).await?, "group owner erased the note");

        // Malformed bodies and malformed decisions on POST /owner/content-erase
        // answer 400 and erase nothing.
        for (who, bad_body) in [
            ("empty object", json!({})),
            ("missing decision", json!({ "cutoff": cutoff_str })),
            (
                "empty decision",
                json!({ "cutoff": cutoff_str, "decision": "" }),
            ),
            (
                "malformed decision",
                json!({ "cutoff": cutoff_str, "decision": "not-a-decision" }),
            ),
            (
                "non-canonical decision",
                json!({ "cutoff": cutoff_str, "decision": format!("v1:0:{person}:01") }),
            ),
            (
                "negative move count decision",
                json!({ "cutoff": cutoff_str, "decision": format!("v1:0:{person}:-1") }),
            ),
            (
                "overflow move count decision",
                json!({ "cutoff": cutoff_str, "decision": format!("v1:0:{person}:18446744073709551616") }),
            ),
            (
                "invalid cutoff",
                json!({ "cutoff": "not-a-timestamp", "decision": decision }),
            ),
            (
                "unknown field",
                json!({ "cutoff": cutoff_str, "decision": decision, "extra": true }),
            ),
        ] {
            let (status, body) =
                owner_content_erase_raw(&client, &base, &valid_bearer, bad_body, None).await?;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{who}: {body}");
            assert!(present(&stack, note).await?, "{who} erased the note");
        }

        // `owner-content` vouch is refused on `/owner/erase` and `/retention/erase`.
        let (status, body) = owner_erase(&client, &base, &valid_bearer, json!({}), None).await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "owner-content on /owner/erase: {body}"
        );
        let (status, body) = retention_erase(&client, &base, &valid_bearer, cutoff).await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "owner-content on /retention/erase: {body}"
        );
        assert!(
            present(&stack, note).await?,
            "note survived cross-route checks"
        );

        running.shutdown().await;
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("owner content route refusals");
}

/// A `decision` token issued by `GET /owner/content` is bound to both the
/// store number and the owner: reusing another owner's decision (before or
/// after a pre-cutoff group move) or reusing a decision from another store
/// with the same move count is refused with `400 Bad Request` and erases
/// nothing.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn the_owner_content_decision_refuses_cross_owner_and_cross_store_reuse() {
    let stack = Stack::new().await;
    migrated_app::migrate_app::<(SpiiceHost, proxiima_example::ExampleSpiice)>(
        stack.database.platform_url(),
    )
    .await;
    let result: TestResult = async {
        let (running, base) = stack
            .boot_app::<(SpiiceHost, proxiima_example::ExampleSpiice)>(&[])
            .await?;
        let client = reqwest::Client::new();
        let pool = sqlx::PgPool::connect(stack.database.platform_url()).await?;

        // 1. Direct cross-owner reuse: Owner A's decision cannot erase Owner B.
        let owner_a = stack.new_person().await?;
        let owner_b = stack.new_person().await?;
        let note_b = own_note(&stack, &running, owner_b).await?;
        let bearer_a = stack.idp.bearer_content(owner_a, &[])?;
        let bearer_b = stack.idp.bearer_content(owner_b, &[])?;
        let (status, body_a) = owner_content_read(&client, &base, &bearer_a, None).await?;
        assert_eq!(status, StatusCode::OK, "{body_a}");
        let decision_a = decision_of(&body_a);
        let cutoff_b = cutoff_now().await;
        let (status, body) =
            owner_content_erase(&client, &base, &bearer_b, cutoff_b, &decision_a, None).await?;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "cross-owner decision must be refused: {body}"
        );
        assert!(
            present(&stack, note_b).await?,
            "Owner B's note must survive cross-owner decision reuse"
        );

        // 2. Cross-owner reuse after a pre-cutoff group series moves into Owner C:
        // Owner A's post-move decision cannot authorize erasing Owner C's newly
        // moved-in pre-cutoff series.
        let owner_c = stack.new_person().await?;
        let group_c = stack.new_group().await?;
        let mut tx = pool.begin().await?;
        sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
            .execute(&mut *tx)
            .await?;
        proxiima_storage_pg::add_group_member(
            &mut tx,
            GroupId::new(group_c),
            OwnerId::new(owner_c),
            Relation::Admin,
        )
        .await?;
        tx.commit().await?;
        let group_c_owner = OwnerId::new(group_c);
        let group_c_admin = proxiima_core::test_fixtures::authenticated_context(
            AuthzContext::for_subject_with_role(
                UserId::new(owner_c),
                [(group_c_owner, Role::admin())],
                AuthPath::HostBearer,
            ),
        );
        let moved_c = running
            .host()
            .engine()
            .ingest_fact(
                &group_c_admin,
                FactWrite::new(
                    group_c_owner,
                    "cross-owner-moved-c",
                    &proxiima_core::AgentNoteV1 {
                        note_id: Uuid::now_v7(),
                        title: "Pre-cutoff group series for C".into(),
                        body: "moved into C after cutoff_c".into(),
                        tags: Vec::new(),
                        idempotency_key: None,
                    },
                ),
            )
            .await?
            .memory_id;
        let cutoff_c = cutoff_now().await;
        running
            .host()
            .engine()
            .move_group_to_personal(&group_c_admin, GroupId::new(group_c))
            .await?;
        let (status, body_a_after) = owner_content_read(&client, &base, &bearer_a, None).await?;
        assert_eq!(status, StatusCode::OK, "{body_a_after}");
        let decision_a_after = decision_of(&body_a_after);
        let bearer_c = stack.idp.bearer_content(owner_c, &[])?;
        let (status, body) =
            owner_content_erase(&client, &base, &bearer_c, cutoff_c, &decision_a_after, None)
                .await?;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "post-move cross-owner decision must be refused: {body}"
        );
        assert!(
            present(&stack, moved_c).await?,
            "Owner C's pre-cutoff moved series must survive cross-owner decision reuse"
        );

        // 3. Two separate stores with distinct store numbers (Store 0 vs Store 1)
        // and the exact same owner-move count (1): Store 0's decision for the
        // same person cannot authorize erasing that person's content on Store 1.
        let database_s1 = SplitRoleDb::create("proxiima_spiice_host_s1", &[]).await?;
        migrated_app::migrate_with_store_number::<(SpiiceHost, proxiima_example::ExampleSpiice)>(
            database_s1.platform_url(),
            1,
        )
        .await?;
        let idp_s1 = Idp::start().await?;
        let stack_s1 = Stack {
            database: database_s1,
            idp: idp_s1,
            forwarder: Uuid::now_v7(),
            member: Uuid::now_v7(),
        };
        let store1_result: TestResult = async {
            let (running_s1, base_s1) = stack_s1
                .boot_app::<(SpiiceHost, proxiima_example::ExampleSpiice)>(&[(
                    "PROXIIMA_STORE_NUMBER",
                    "1",
                )])
                .await?;
            let shared_person = Uuid::now_v7();
            stack.register_person(shared_person).await?;
            stack_s1.register_person(shared_person).await?;
            let note_s1 = own_note(&stack_s1, &running_s1, shared_person).await?;

            // Advance Store 1's move count to 1 so it matches Store 0's move count.
            let g_s1 = stack_s1.new_group().await?;
            let mover_s1 = stack_s1.new_person().await?;
            let pool_s1 = sqlx::PgPool::connect(stack_s1.database.platform_url()).await?;
            let mut tx_s1 = pool_s1.begin().await?;
            sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
                .execute(&mut *tx_s1)
                .await?;
            proxiima_storage_pg::add_group_member(
                &mut tx_s1,
                GroupId::new(g_s1),
                OwnerId::new(mover_s1),
                Relation::Admin,
            )
            .await?;
            tx_s1.commit().await?;
            pool_s1.close().await;
            let g_s1_owner = OwnerId::new(g_s1);
            let g_s1_admin = proxiima_core::test_fixtures::authenticated_context(
                AuthzContext::for_subject_with_role(
                    UserId::new(mover_s1),
                    [(g_s1_owner, Role::admin())],
                    AuthPath::HostBearer,
                ),
            );
            running_s1
                .host()
                .engine()
                .ingest_fact(
                    &g_s1_admin,
                    FactWrite::new(
                        g_s1_owner,
                        "sync-move-s1",
                        &proxiima_core::AgentNoteV1 {
                            note_id: Uuid::now_v7(),
                            title: "sync".into(),
                            body: "sync".into(),
                            tags: Vec::new(),
                            idempotency_key: None,
                        },
                    ),
                )
                .await?;
            running_s1
                .host()
                .engine()
                .move_group_to_personal(&g_s1_admin, GroupId::new(g_s1))
                .await?;

            let bearer_s0 = stack.idp.bearer_content(shared_person, &[])?;
            let (status, body_s0) = owner_content_read(&client, &base, &bearer_s0, None).await?;
            assert_eq!(status, StatusCode::OK, "{body_s0}");
            let decision_s0 = decision_of(&body_s0);

            let bearer_s1 = stack_s1.idp.bearer_content(shared_person, &[])?;
            let cutoff_s1 = cutoff_now().await;
            let (status, body) =
                owner_content_erase(&client, &base_s1, &bearer_s1, cutoff_s1, &decision_s0, None)
                    .await?;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "cross-store decision must be refused: {body}"
            );
            assert!(
                present(&stack_s1, note_s1).await?,
                "Store 1 note must survive Store 0 decision reuse"
            );

            // Store 1's own decision for the same person succeeds cleanly.
            let (status, body_s1) = owner_content_read(&client, &base_s1, &bearer_s1, None).await?;
            assert_eq!(status, StatusCode::OK, "{body_s1}");
            let decision_s1 = decision_of(&body_s1);
            let (status, body) =
                owner_content_erase(&client, &base_s1, &bearer_s1, cutoff_s1, &decision_s1, None)
                    .await?;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["outcome"], "erased", "{body}");
            assert!(!present(&stack_s1, note_s1).await?);

            running_s1.shutdown().await;
            Ok(())
        }
        .await;
        stack_s1.cleanup();
        store1_result?;

        pool.close().await;
        running.shutdown().await;
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("owner content decision binding");
}

/// Seed `owner`'s receipt for the file `seed` in `store`, reading
/// `objects/<mint>`, with the blob it completes when the owner has none.
async fn seed_receipt(
    pool: &sqlx::PgPool,
    owner: Uuid,
    seed: u8,
    store: &str,
    upload_id: Uuid,
    mint: Uuid,
    reused_here: Option<bool>,
) -> TestResult {
    let blob_id: Uuid = sqlx::query_scalar(
        "INSERT INTO proxiima_core.blob (owner_id, schema_id, content_hash)
         VALUES ($1, $2, $3)
         ON CONFLICT (owner_id, schema_id, content_hash)
            DO UPDATE SET owner_id = EXCLUDED.owner_id
         RETURNING blob_id",
    )
    .bind(owner)
    .bind(UPLOADED_BLOB_SCHEMA_ID)
    .bind(vec![seed; 32])
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "INSERT INTO proxiima_core.blob_uploads
             (upload_id, owner_id, bucket, object_store, object_key, filename, mime,
              expected_byte_len, status, blob_id, sha256, etag, expires_at, completed_at,
              content_hash, mounted_from_upload_id, reused_here)
         VALUES ($1, $2, 'bucket', $3, $4, 'cited.pdf', 'application/pdf', 1,
                 'completed', $5, $6, 'etag-1', now() + interval '1 hour', now(), $6, $7, $8)",
    )
    .bind(upload_id)
    .bind(owner)
    .bind(store)
    .bind(format!("objects/{mint}"))
    .bind(blob_id)
    .bind(vec![seed; 32])
    .bind((upload_id != mint).then_some(mint))
    .bind(reused_here)
    .execute(pool)
    .await?;
    Ok(())
}

/// The keys owed in `store`, sorted.
async fn owed_in(pool: &sqlx::PgPool, store: &str) -> TestResult<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT object_key FROM proxiima_core.cold_purge_pending
          WHERE object_store = $1 ORDER BY object_key",
    )
    .bind(store)
    .fetch_all(pool)
    .await?)
}

/// Read `owner`'s content, one cited file, and erase it through the route,
/// leaving debts pending.
async fn erase_every_file(
    stack: &Stack,
    client: &reqwest::Client,
    base: &str,
    owner: Uuid,
) -> TestResult {
    let bearer = stack.idp.bearer_content(owner, &[])?;
    let (status, body) = owner_content_read(client, base, &bearer, None).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["cited_files"], 1, "{body}");
    let decision = decision_of(&body);
    let cutoff = cutoff_now().await;
    let (status, body) =
        owner_content_erase(client, base, &bearer, cutoff, &decision, None).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["outcome"], "erased", "{body}");
    assert_eq!(body["objects_pending"], true, "{body}");
    Ok(())
}

/// A person uploaded one file twice and the second receipt reuses the
/// first's object; another person's receipt mounts that object, as a
/// transfer's mount leaves it. Erasing the first person's content through
/// the route owes each of their receipts' own keys and leaves the shared
/// object to the surviving reference; erasing the second person's content
/// then owes it once (`Proxiima.ObjectMaintenance.owesAtEnd`). The store is
/// one this host does not serve, so the debts stay to be read.
#[tokio::test]
async fn the_owner_content_erase_leaves_a_shared_payload_to_its_last_reference() {
    const STORE: &str = "s3:aws/bucket";
    let stack = Stack::new().await;
    migrated_app::migrate_app::<(SpiiceHost, proxiima_example::ExampleSpiice)>(
        stack.database.platform_url(),
    )
    .await;
    let result: TestResult = async {
        let (running, base) = stack
            .boot_app::<(SpiiceHost, proxiima_example::ExampleSpiice)>(&[])
            .await?;
        let client = reqwest::Client::new();
        let person = stack.new_person().await?;
        let survivor = stack.new_person().await?;
        let (first, second, mount) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let admin_pool = sqlx::PgPool::connect(&stack.database.admin_url()).await?;
        seed_receipt(&admin_pool, person, 44, STORE, first, first, None).await?;
        seed_receipt(&admin_pool, person, 44, STORE, second, first, Some(true)).await?;
        seed_receipt(&admin_pool, survivor, 44, STORE, mount, first, None).await?;
        seed_cited_fact(&stack, &running, person, "shared", 44, Some(STORE)).await?;
        let kept = seed_cited_fact(&stack, &running, survivor, "kept", 44, Some(STORE)).await?;

        erase_every_file(&stack, &client, &base, person).await?;
        let mut owed = vec![
            format!("objects/{second}"),
            format!("pending/{first}"),
            format!("pending/{second}"),
        ];
        owed.sort();
        assert_eq!(
            owed_in(&admin_pool, STORE).await?,
            owed,
            "the shared object stays with its surviving reference"
        );
        let surviving: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM proxiima_core.blob_uploads WHERE upload_id = $1",
        )
        .bind(mount)
        .fetch_one(&admin_pool)
        .await?;
        assert_eq!(surviving, 1, "the surviving receipt stays");
        assert!(present(&stack, kept).await?, "the surviving Fact stays");

        erase_every_file(&stack, &client, &base, survivor).await?;
        owed.push(format!("objects/{first}"));
        owed.sort();
        assert_eq!(
            owed_in(&admin_pool, STORE).await?,
            owed,
            "the last reference owes the shared object once"
        );
        admin_pool.close().await;

        running.shutdown().await;
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("a shared payload through the content route");
}
