//! Exact-version typed fork coverage.

use crate::example_engine;

use example_engine::ExampleEngine;
use proxiima::spiice::SpiiceBundle;
use proxiima_core::memory::payloads::AgentDerivationV1;
use proxiima_core::owner_inverse::{EraseAuthorization, OwnerEraseTarget, OwnerSurfaces};
use proxiima_core::storage_ports::OwnerInversePort;
use proxiima_core::test_fixtures::authenticated_context;
use proxiima_core::verbs::goal_write::{GoalAuthorship, GoalCreateRequest, GoalTopologyWrite};
use proxiima_core::verbs::idempotency::IdempotencyKey;
use proxiima_core::verbs::query::{
    EdgeFilter, EdgeReadRequest, EntityKind, QueryRequest, SupersessionStatus,
};
use proxiima_core::{
    AuthPath, AuthzContext, ContentFingerprint, DerivationIdentity, DerivedMemory,
    DerivedMemoryOutcome, EdgeKind, EntityRef, FactWrite, ForkMemoryRequest,
    GoalAudienceGrantInput, GoalHandle, GoalPublicationInput, InputContractId, InterpretationV1,
    KeyScope, MemoryDestination, MemoryId, MemoryKind, MemoryTarget, OperatorId, OwnerId,
    ProtocolError, PublicationUse, ReadPin, ReadSet, RequestKey, Role, SeriesHandle,
    SimpleTextGoalV1, SpiiceRegistry, UserId,
};
use proxiima_example::NoteV1;
use proxiima_storage_pg::test_fixtures::cited_abstraction_from_template;
use uuid::Uuid;

fn direct(subject: UserId) -> AuthzContext {
    authenticated_context(AuthzContext::for_subject(subject, AuthPath::HostBearer))
}

fn interpretation(fact: MemoryId, claim: &str) -> InterpretationV1 {
    InterpretationV1::fixture(claim, 90, [(fact, MemoryKind::Fact)])
}

fn fork_identity() -> DerivationIdentity {
    DerivationIdentity::new(
        OperatorId::new(Uuid::now_v7()),
        InputContractId::new(Uuid::now_v7()),
    )
}

async fn seed_fork_blob(
    pool: &sqlx::PgPool,
    owner: OwnerId,
    hash: &[u8],
) -> Result<(Uuid, Uuid), sqlx::Error> {
    // Raw INSERT: no write path for blob_uploads reachable here (no object store); the
    // blob row it holds goes with it.
    let blob_id: Uuid = sqlx::query_scalar(
        "INSERT INTO proxiima_core.blob (owner_id, schema_id, content_hash)
         VALUES ($1, 'core/uploaded-blob-v1', $2) RETURNING blob_id",
    )
    .bind(owner.into_inner())
    .bind(hash)
    .fetch_one(pool)
    .await?;
    // Raw INSERT: no write path for blob_uploads reachable here (no object store).
    let upload_id: Uuid = sqlx::query_scalar(
        "INSERT INTO proxiima_core.blob_uploads
             (owner_id, bucket, object_store, object_key, filename, mime,
              expected_byte_len, status, blob_id, sha256, content_hash,
              expires_at, completed_at)
         VALUES ($1, 'bucket', 's3:aws/bucket', 'placeholder', 'fork.bin',
                 'application/octet-stream', 3, 'completed', $2, $3, $3,
                 now() + interval '1 day', now())
         RETURNING upload_id",
    )
    .bind(owner.into_inner())
    .bind(blob_id)
    .bind(hash)
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "UPDATE proxiima_core.blob_uploads
            SET object_key = 'objects/' || upload_id::text
          WHERE upload_id = $1",
    )
    .bind(upload_id)
    .execute(pool)
    .await?;
    Ok((blob_id, upload_id))
}

struct CitedAbstraction {
    memory: MemoryId,
    blob: Uuid,
    upload: Uuid,
}

async fn cited_abstraction_source(
    host: &ExampleEngine,
    auth: &AuthzContext,
    owner: OwnerId,
) -> CitedAbstraction {
    let notebook = host.notebook(&owner).await;
    let mut unit = host
        .engine
        .unit_of_work(auth)
        .await
        .expect("open source unit");
    let fact = unit
        .ingest_fact(FactWrite::new(
            owner,
            "fork-citation",
            &NoteV1 {
                notebook_id: notebook,
                key: "source fact".into(),
                body: "source evidence".into(),
                written_at: time::OffsetDateTime::now_utc(),
            },
        ))
        .await
        .expect("source fact")
        .memory_id;
    let template = unit
        .derive_memory(
            DerivedMemory::abstraction(
                MemoryTarget::Series(SeriesHandle::new(Uuid::now_v7())),
                owner,
                "cited abstraction",
                AgentDerivationV1 {
                    title: "cited abstraction".into(),
                    body: "source body".into(),
                    tags: Vec::new(),
                    idempotency_key: None,
                    model_id: "fork-test".into(),
                    client_name: "fork-test".into(),
                    client_version: "1".into(),
                },
                [fact],
                fork_identity(),
            )
            .expect("typed abstraction"),
        )
        .await
        .expect("source abstraction")
        .memory_id;
    unit.commit().await.expect("commit source");
    let hash = [71_u8; 32];
    let (blob, upload) = seed_fork_blob(&host.pool, owner, &hash)
        .await
        .expect("seed cited source blob");
    let memory = cited_abstraction_from_template(&host.pool, template, blob)
        .await
        .expect("cited abstraction fixture");
    CitedAbstraction {
        memory,
        blob,
        upload,
    }
}

async fn assert_citation_mount(
    host: &ExampleEngine,
    source: &CitedAbstraction,
    fork: MemoryId,
    destination: OwnerId,
) -> Uuid {
    let (fork_blob, owner, schema, hash): (Uuid, Uuid, String, Vec<u8>) = sqlx::query_as(
        "SELECT m.blob_id, b.owner_id, b.schema_id, b.content_hash
           FROM proxiima_core.memory m
           JOIN proxiima_core.blob b ON b.blob_id = m.blob_id
          WHERE m.t = $1",
    )
    .bind(fork.into_inner())
    .fetch_one(&host.pool)
    .await
    .expect("fork citation metadata");
    assert_ne!(fork_blob, source.blob);
    assert_eq!(owner, destination.into_inner());
    assert_eq!(schema, "core/uploaded-blob-v1");
    assert_eq!(hash, [71_u8; 32]);
    let (source_key, fork_key, mounted_from): (String, String, Uuid) = sqlx::query_as(
        "SELECT source.object_key, mounted.object_key, mounted.mounted_from_upload_id
           FROM proxiima_core.blob_uploads source
           JOIN proxiima_core.blob_uploads mounted
             ON mounted.blob_id = $2 AND mounted.owner_id = $3
          WHERE source.upload_id = $1",
    )
    .bind(source.upload)
    .bind(fork_blob)
    .bind(destination.into_inner())
    .fetch_one(&host.pool)
    .await
    .expect("source and mounted upload rows");
    assert_eq!(fork_key, source_key);
    assert_eq!(mounted_from, source.upload);
    fork_blob
}

async fn erase_grounding_and_clean_fork(
    host: &ExampleEngine,
    source_auth: &AuthzContext,
    destination_auth: &AuthzContext,
    fact: MemoryId,
    fork_head: MemoryId,
) -> MemoryId {
    let source_owner = OwnerId::from(source_auth.subject());
    let destination_owner = OwnerId::from(destination_auth.subject());
    let mut erase = host
        .engine
        .unit_of_work(source_auth)
        .await
        .expect("erase unit");
    let receipt = erase
        .erase_own_series(
            proxiima_example::SPIICE_ID,
            source_owner,
            proxiima_core::verbs::own_erase::SeriesSelection::Ids(vec![fact]),
            proxiima_core::verbs::own_erase::EraseMode::Erase,
        )
        .await
        .expect("source owner erases its Fact");
    assert!(receipt.versions.contains(&fact));
    erase.commit().await.expect("commit source erase");

    let mut rejected = host
        .engine
        .unit_of_work(destination_auth)
        .await
        .expect("rejected revision unit");
    assert!(
        rejected
            .derive_memory(DerivedMemory::interpretation(
                MemoryTarget::Revision(fork_head),
                destination_owner,
                "erased evidence cannot be declared again",
                interpretation(fact, "must fail"),
            ))
            .await
            .is_err()
    );
    drop(rejected);

    let notebook = host.notebook(&destination_owner).await;
    let mut clean = host
        .engine
        .unit_of_work(destination_auth)
        .await
        .expect("cleanup revision unit");
    let replacement = clean
        .ingest_fact(FactWrite::new(
            destination_owner,
            "fork-cleanup",
            &NoteV1 {
                notebook_id: notebook,
                key: "replacement evidence".into(),
                body: "independent evidence".into(),
                written_at: time::OffsetDateTime::now_utc(),
            },
        ))
        .await
        .expect("destination evidence")
        .memory_id;
    let successor = clean
        .derive_memory(DerivedMemory::interpretation(
            MemoryTarget::Revision(fork_head),
            destination_owner,
            "replace erased grounding",
            interpretation(replacement, "independent claim"),
        ))
        .await
        .expect("erased grounding can be removed from a surviving fork")
        .memory_id;
    clean.commit().await.expect("commit independent revision");
    let mut query = QueryRequest::readable();
    query.memory_ids = vec![successor];
    let row = host
        .engine
        .query(destination_auth, &query)
        .await
        .expect("read surviving fork")
        .memories
        .into_iter()
        .next()
        .expect("surviving fork revision");
    assert!(row.refs.contains(&replacement));
    assert!(!row.refs.contains(&fact));
    successor
}

async fn create_goal(
    host: &ExampleEngine,
    authz: &AuthzContext,
    owner: OwnerId,
    key: &str,
) -> GoalHandle {
    let mut unit = host
        .engine
        .unit_of_work(authz)
        .await
        .expect("open goal unit");
    let goal = unit
        .create_goal(GoalCreateRequest {
            owner,
            topology: GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new())
                .expect("unmotivated Goal"),
            title: key.into(),
            text: "fork destination".into(),
            payload: SimpleTextGoalV1 {},
            request_id: IdempotencyKey::new(key).expect("goal request key"),
            authorship: GoalAuthorship::User,
            author_self_perspective_id: None,
        })
        .await
        .expect("create Goal");
    unit.commit().await.expect("commit Goal");
    let handle: Uuid = sqlx::query_scalar("SELECT handle FROM proxiima_core.goal WHERE t=$1")
        .bind(goal.goal_id.into_inner())
        .fetch_one(&host.pool)
        .await
        .expect("Goal handle");
    GoalHandle::new(handle)
}

async fn publish_cited_fork(
    host: &ExampleEngine,
    auth: &AuthzContext,
    memory: MemoryId,
    recipient: UserId,
) -> GoalHandle {
    let owner = OwnerId::from(auth.subject());
    let goal = create_goal(host, auth, owner, "citation fork").await;
    host.engine
        .grant_goal_access(
            auth,
            &GoalAudienceGrantInput {
                goal,
                subject: recipient.into(),
                role: Role::editor(),
                expires_at: None,
            },
        )
        .await
        .expect("grant fork editor");
    host.engine
        .publish_to_goal(
            auth,
            &GoalPublicationInput {
                goal,
                memory,
                permitted_use: PublicationUse::Fork,
            },
        )
        .await
        .expect("publish fork source");
    goal
}

async fn citation_row_counts(pool: &sqlx::PgPool) -> (i64, i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM proxiima_core.memory),
                (SELECT count(*) FROM proxiima_core.blob),
                (SELECT count(*) FROM proxiima_core.blob_uploads)",
    )
    .fetch_one(pool)
    .await
    .expect("memory and citation census")
}

#[tokio::test(flavor = "multi_thread")]
async fn typed_perspective_fork_is_a_new_series_and_replays_by_key() {
    let host = ExampleEngine::new("proxiima_memory_fork", |_| {}).await;
    let user = UserId::new(Uuid::now_v7());
    let owner = OwnerId::from(user);
    let authz = authenticated_context(AuthzContext::for_subject(user, AuthPath::HostBearer));
    let notebook = host.notebook(&owner).await;
    let mut unit = host.engine.unit_of_work(&authz).await.expect("open unit");
    let fact = unit
        .ingest_fact(FactWrite::new(
            owner,
            "fork",
            &NoteV1 {
                notebook_id: notebook,
                key: "source".into(),
                body: "source evidence".into(),
                written_at: time::OffsetDateTime::now_utc(),
            },
        ))
        .await
        .expect("fact")
        .memory_id;
    let source = unit
        .derive_memory(DerivedMemory::interpretation(
            MemoryTarget::Series(SeriesHandle::new(Uuid::now_v7())),
            owner,
            "source perspective",
            InterpretationV1::fixture("source", 90, [(fact, MemoryKind::Fact)]),
        ))
        .await
        .expect("perspective")
        .memory_id;
    unit.commit().await.expect("commit source");
    let request = ForkMemoryRequest {
        source,
        destination: MemoryDestination::Owner(owner),
        other_store_pins: Vec::new(),
        request_id: IdempotencyKey::new("fork-key").expect("key"),
    };
    let first = host
        .engine
        .fork_memory(&authz, &request)
        .await
        .expect("fork");
    assert_ne!(first.memory_id, source);
    assert_ne!(first.handle.into_inner(), source.into_inner());
    assert_eq!(first.forked_from, source);
    let replay = host
        .engine
        .fork_memory(&authz, &request)
        .await
        .expect("replay");
    assert_eq!(replay.memory_id, first.memory_id);
    assert!(replay.idempotent_replay);
    host.pool.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cross_owner_abstraction_fork_mounts_citation_without_copying_bytes() {
    let host = ExampleEngine::new("proxiima_memory_fork_citation", |_| {}).await;
    let alice = UserId::new(Uuid::now_v7());
    let bob = UserId::new(Uuid::now_v7());
    let alice_owner = OwnerId::from(alice);
    let bob_owner = OwnerId::from(bob);
    let alice_auth = direct(alice);
    let bob_auth = direct(bob);
    let source = cited_abstraction_source(&host, &alice_auth, alice_owner).await;

    publish_cited_fork(&host, &alice_auth, source.memory, bob).await;

    let request = ForkMemoryRequest {
        source: source.memory,
        destination: MemoryDestination::Owner(bob_owner),
        other_store_pins: Vec::new(),
        request_id: IdempotencyKey::new("cited-abstraction-fork").expect("fork key"),
    };
    let fork = host
        .engine
        .fork_memory(&bob_auth, &request)
        .await
        .expect("cross-owner cited abstraction fork");

    let fork_blob = assert_citation_mount(&host, &source, fork.memory_id, bob_owner).await;

    let upload_count_before: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM proxiima_core.blob_uploads WHERE blob_id = $1",
    )
    .bind(fork_blob)
    .fetch_one(&host.pool)
    .await
    .expect("fork upload count");
    let replay = host
        .engine
        .fork_memory(&bob_auth, &request)
        .await
        .expect("idempotent cited fork replay");
    assert!(replay.idempotent_replay);
    assert_eq!(replay.memory_id, fork.memory_id);
    let upload_count_after: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM proxiima_core.blob_uploads WHERE blob_id = $1",
    )
    .bind(fork_blob)
    .fetch_one(&host.pool)
    .await
    .expect("replayed fork upload count");
    assert_eq!(upload_count_after, upload_count_before);

    let another = host
        .engine
        .fork_memory(
            &bob_auth,
            &ForkMemoryRequest {
                other_store_pins: Vec::new(),
                request_id: IdempotencyKey::new("another-cited-fork").expect("fork key"),
                ..request
            },
        )
        .await
        .expect("another fork deduplicates the destination citation");
    assert_ne!(another.memory_id, fork.memory_id);
    let another_blob = assert_citation_mount(&host, &source, another.memory_id, bob_owner).await;
    assert_eq!(another_blob, fork_blob);
    assert_eq!(citation_row_counts(&host.pool).await.2, 2);

    let source_owner_after: Uuid =
        sqlx::query_scalar("SELECT owner_id FROM proxiima_core.blob WHERE blob_id = $1")
            .bind(source.blob)
            .fetch_one(&host.pool)
            .await
            .expect("source blob survives");
    assert_eq!(source_owner_after, alice_owner.into_inner());
}

#[tokio::test(flavor = "multi_thread")]
async fn same_owner_abstraction_fork_reuses_its_citation() {
    let host = ExampleEngine::new("proxiima_fork_citation_same_owner", |_| {}).await;
    let user = UserId::new(Uuid::now_v7());
    let owner = OwnerId::from(user);
    let auth = direct(user);
    let source = cited_abstraction_source(&host, &auth, owner).await;
    let before = citation_row_counts(&host.pool).await;
    let fork = host
        .engine
        .fork_memory(
            &auth,
            &ForkMemoryRequest {
                source: source.memory,
                destination: MemoryDestination::Owner(owner),
                other_store_pins: Vec::new(),
                request_id: IdempotencyKey::new("same-owner-citation").expect("fork key"),
            },
        )
        .await
        .expect("fork with same-owner citation");
    let cited: Uuid = sqlx::query_scalar("SELECT blob_id FROM proxiima_core.memory WHERE t=$1")
        .bind(fork.memory_id.into_inner())
        .fetch_one(&host.pool)
        .await
        .expect("fork citation");
    assert_eq!(cited, source.blob);
    assert_eq!(
        citation_row_counts(&host.pool).await,
        (before.0 + 1, before.1, before.2)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_captured_upload_refuses_the_fork_atomically() {
    let host = ExampleEngine::new("proxiima_fork_citation_missing_upload", |_| {}).await;
    let alice = UserId::new(Uuid::now_v7());
    let bob = UserId::new(Uuid::now_v7());
    let auth = direct(alice);
    let source = cited_abstraction_source(&host, &auth, OwnerId::from(alice)).await;
    let goal = publish_cited_fork(&host, &auth, source.memory, bob).await;
    sqlx::query("UPDATE proxiima_core.goal_memory_publication SET cited_upload_id=NULL WHERE goal_handle=$1 AND memory_t=$2")
        .bind(goal.into_inner()).bind(source.memory.into_inner())
        .execute(&host.pool).await.expect("simulate missing captured upload");
    let before = citation_row_counts(&host.pool).await;
    let result = host
        .engine
        .fork_memory(
            &direct(bob),
            &ForkMemoryRequest {
                source: source.memory,
                destination: MemoryDestination::Owner(OwnerId::from(bob)),
                other_store_pins: Vec::new(),
                request_id: IdempotencyKey::new("missing-captured-upload").expect("fork key"),
            },
        )
        .await;
    assert!(
        result.is_err(),
        "missing publication capture must not select private uploads"
    );
    assert_eq!(
        citation_row_counts(&host.pool).await,
        before,
        "failed fork leaves no memory or mount"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_foreign_owner_citation_refuses_the_fork_atomically() {
    let host = ExampleEngine::new("proxiima_fork_citation_foreign_owner", |_| {}).await;
    let alice = UserId::new(Uuid::now_v7());
    let bob = UserId::new(Uuid::now_v7());
    let auth = direct(alice);
    let owner = OwnerId::from(alice);
    let source = cited_abstraction_source(&host, &auth, owner).await;
    create_goal(
        &host,
        &direct(bob),
        OwnerId::from(bob),
        "register blob owner",
    )
    .await;
    let (foreign_blob, _) = seed_fork_blob(&host.pool, OwnerId::from(bob), &[72; 32])
        .await
        .expect("foreign-owner citation fixture");
    let malformed = cited_abstraction_from_template(&host.pool, source.memory, foreign_blob)
        .await
        .expect("simulate a stored citation with a foreign owner");
    let before = citation_row_counts(&host.pool).await;
    let result = host
        .engine
        .fork_memory(
            &auth,
            &ForkMemoryRequest {
                source: malformed,
                destination: MemoryDestination::Owner(owner),
                other_store_pins: Vec::new(),
                request_id: IdempotencyKey::new("foreign-citation").expect("fork key"),
            },
        )
        .await;
    assert!(result.is_err(), "fork must refuse a foreign-owner citation");
    assert_eq!(
        citation_row_counts(&host.pool).await,
        before,
        "failed fork leaves no memory or mount"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[expect(
    clippy::too_many_lines,
    reason = "cross-owner fork acceptance keeps consent, visibility, and erase evidence together"
)]
async fn cross_owner_fork_requires_fork_consent_and_goal_write_role() {
    let host = ExampleEngine::new("proxiima_memory_fork_cross_owner", |_| {}).await;
    let alice = UserId::new(Uuid::now_v7());
    let bob = UserId::new(Uuid::now_v7());
    let carol = UserId::new(Uuid::now_v7());
    let alice_owner = OwnerId::from(alice);
    let bob_owner = OwnerId::from(bob);
    let alice_auth = direct(alice);
    let bob_auth = direct(bob);
    let carol_auth = direct(carol);
    assert!(!bob_auth.may_read(&alice_owner, MemoryKind::Perspective));
    assert_eq!(bob_auth.role_for_owner(&alice_owner), None);

    let notebook = host.notebook(&alice_owner).await;
    let mut unit = host
        .engine
        .unit_of_work(&alice_auth)
        .await
        .expect("open source unit");
    let fact = unit
        .ingest_fact(FactWrite::new(
            alice_owner,
            "cross-owner-fork",
            &NoteV1 {
                notebook_id: notebook,
                key: "private fact".into(),
                body: "Alice-only evidence".into(),
                written_at: time::OffsetDateTime::now_utc(),
            },
        ))
        .await
        .expect("fact")
        .memory_id;
    let source = unit
        .derive_memory(DerivedMemory::interpretation(
            MemoryTarget::Series(SeriesHandle::new(Uuid::now_v7())),
            alice_owner,
            "published perspective",
            interpretation(fact, "same payload"),
        ))
        .await
        .expect("perspective")
        .memory_id;
    unit.commit().await.expect("commit source");

    let source_row = {
        let mut query = QueryRequest::readable();
        query.entity_kind = Some(EntityKind::Perspective);
        query.memory_ids = vec![source];
        host.engine
            .query(&alice_auth, &query)
            .await
            .expect("read source")
            .memories
            .into_iter()
            .next()
            .expect("source row")
    };

    let read_goal = create_goal(&host, &alice_auth, alice_owner, "read-only").await;
    host.engine
        .grant_goal_access(
            &alice_auth,
            &GoalAudienceGrantInput {
                goal: read_goal,
                subject: bob.into(),
                role: Role::viewer().with_goals(proxiima_core::GoalAccess::Reads),
                expires_at: None,
            },
        )
        .await
        .expect("grant source viewer");
    host.engine
        .publish_to_goal(
            &alice_auth,
            &GoalPublicationInput {
                goal: read_goal,
                memory: source,
                permitted_use: PublicationUse::Read,
            },
        )
        .await
        .expect("publish read-only source");
    let mut published_query = QueryRequest::readable();
    published_query.entity_kind = Some(EntityKind::Perspective);
    published_query.memory_ids = vec![source];
    assert_eq!(
        host.engine
            .query(&bob_auth, &published_query)
            .await
            .expect("read published perspective")
            .memories
            .iter()
            .map(|row| row.id)
            .collect::<Vec<_>>(),
        vec![source]
    );

    let owner_request = |key: &str| ForkMemoryRequest {
        source,
        destination: MemoryDestination::Owner(bob_owner),
        other_store_pins: Vec::new(),
        request_id: IdempotencyKey::new(key).expect("fork request key"),
    };
    assert!(
        host.engine
            .fork_memory(&bob_auth, &owner_request("read-only-fork"))
            .await
            .is_err()
    );

    host.engine
        .publish_to_goal(
            &alice_auth,
            &GoalPublicationInput {
                goal: read_goal,
                memory: source,
                permitted_use: PublicationUse::Fork,
            },
        )
        .await
        .expect("upgrade source to fork publication");
    let owner_fork = host
        .engine
        .fork_memory(&bob_auth, &owner_request("fork-owner"))
        .await
        .expect("fork into Bob owner");
    assert_eq!(owner_fork.forked_from, source);
    assert_ne!(owner_fork.memory_id, source);
    assert_ne!(owner_fork.handle.into_inner(), source_row.handle);

    let mut fork_query = QueryRequest::readable();
    fork_query.entity_kind = Some(EntityKind::Perspective);
    fork_query.memory_ids = vec![owner_fork.memory_id];
    let fork_row = host
        .engine
        .query(&bob_auth, &fork_query)
        .await
        .expect("read Bob fork")
        .memories
        .into_iter()
        .next()
        .expect("fork row");
    assert_eq!(fork_row.owner, bob_owner);
    assert_eq!(fork_row.payload, source_row.payload);
    assert_eq!(fork_row.refs, source_row.refs);
    assert_eq!(fork_row.origins, source_row.origins);

    let mut fact_query = QueryRequest::readable();
    fact_query.entity_kind = Some(EntityKind::Fact);
    fact_query.memory_ids = vec![fact];
    assert!(
        host.engine
            .query(&bob_auth, &fact_query)
            .await
            .expect("hidden fact query")
            .memories
            .is_empty()
    );

    let unknown_fact = MemoryId::new(Uuid::now_v7());
    let mut invalid_bob_unit = host
        .engine
        .unit_of_work(&bob_auth)
        .await
        .expect("open invalid Bob revision unit");
    assert!(
        invalid_bob_unit
            .derive_memory(DerivedMemory::interpretation(
                MemoryTarget::Revision(owner_fork.memory_id),
                bob_owner,
                "unknown hidden evidence",
                interpretation(unknown_fact, "must fail"),
            ))
            .await
            .is_err()
    );

    let mut bob_unit = host
        .engine
        .unit_of_work(&bob_auth)
        .await
        .expect("open Bob revision unit");
    let revised_fork = bob_unit
        .derive_memory(DerivedMemory::interpretation(
            MemoryTarget::Revision(owner_fork.memory_id),
            bob_owner,
            "Bob revision",
            interpretation(fact, "revised without evidence access"),
        ))
        .await
        .expect("revise fork without reading hidden Fact")
        .memory_id;
    bob_unit.commit().await.expect("commit Bob revision");
    assert_ne!(revised_fork, owner_fork.memory_id);

    let mut fork_history_query = QueryRequest::readable();
    fork_history_query.entity_kind = Some(EntityKind::Perspective);
    fork_history_query.supersession = SupersessionStatus::IncludeSuperseded;
    fork_history_query.memory_ids = vec![owner_fork.memory_id, revised_fork];
    let fork_history = host
        .engine
        .query(&bob_auth, &fork_history_query)
        .await
        .expect("read fork history")
        .memories;
    let revised_row = fork_history
        .iter()
        .find(|row| row.id == revised_fork)
        .expect("revised fork row");
    assert!(revised_row.refs.contains(&fact));
    assert!(
        host.engine
            .query(&bob_auth, &fact_query)
            .await
            .expect("hidden fact remains hidden")
            .memories
            .is_empty()
    );

    let replay = host
        .engine
        .fork_memory(&bob_auth, &owner_request("fork-owner"))
        .await
        .expect("replay original fork after later revision");
    assert!(replay.idempotent_replay);
    assert_eq!(replay.memory_id, owner_fork.memory_id);
    let original_after_revision = fork_history
        .iter()
        .find(|row| row.id == owner_fork.memory_id)
        .expect("original fork row");
    assert_eq!(original_after_revision.payload, source_row.payload);

    let source_two = {
        let mut unit = host
            .engine
            .unit_of_work(&alice_auth)
            .await
            .expect("open second source unit");
        let second = unit
            .derive_memory(DerivedMemory::interpretation(
                MemoryTarget::Series(SeriesHandle::new(Uuid::now_v7())),
                alice_owner,
                "second source",
                interpretation(fact, "second source"),
            ))
            .await
            .expect("second perspective")
            .memory_id;
        unit.commit().await.expect("commit second source");
        second
    };
    host.engine
        .publish_to_goal(
            &alice_auth,
            &GoalPublicationInput {
                goal: read_goal,
                memory: source_two,
                permitted_use: PublicationUse::Fork,
            },
        )
        .await
        .expect("publish second fork source");
    assert!(
        host.engine
            .fork_memory(
                &bob_auth,
                &ForkMemoryRequest {
                    source: source_two,
                    destination: MemoryDestination::Owner(bob_owner),
                    other_store_pins: Vec::new(),
                    request_id: IdempotencyKey::new("fork-owner").expect("reused request key"),
                },
            )
            .await
            .is_err()
    );

    let editor_goal = create_goal(&host, &alice_auth, alice_owner, "editor-destination").await;
    host.engine
        .grant_goal_access(
            &alice_auth,
            &GoalAudienceGrantInput {
                goal: editor_goal,
                subject: bob.into(),
                role: Role::editor(),
                expires_at: None,
            },
        )
        .await
        .expect("grant editor");
    host.engine
        .publish_to_goal(
            &alice_auth,
            &GoalPublicationInput {
                goal: editor_goal,
                memory: source,
                permitted_use: PublicationUse::Fork,
            },
        )
        .await
        .expect("publish goal fork source");
    host.engine
        .grant_goal_access(
            &alice_auth,
            &GoalAudienceGrantInput {
                goal: editor_goal,
                subject: carol.into(),
                role: Role::editor(),
                expires_at: None,
            },
        )
        .await
        .expect("grant second editor");
    let bob_same_key = host
        .engine
        .fork_memory(
            &bob_auth,
            &ForkMemoryRequest {
                source,
                destination: MemoryDestination::WorkingGoal(editor_goal),
                other_store_pins: Vec::new(),
                request_id: IdempotencyKey::new("same-goal-collaborator-key").expect("fork key"),
            },
        )
        .await
        .expect("Bob same-key Goal fork");
    let carol_same_key = host
        .engine
        .fork_memory(
            &carol_auth,
            &ForkMemoryRequest {
                source,
                destination: MemoryDestination::WorkingGoal(editor_goal),
                other_store_pins: Vec::new(),
                request_id: IdempotencyKey::new("same-goal-collaborator-key").expect("fork key"),
            },
        )
        .await
        .expect("Carol same-key Goal fork");
    assert_ne!(bob_same_key.memory_id, carol_same_key.memory_id);
    let bob_replay = host
        .engine
        .fork_memory(
            &bob_auth,
            &ForkMemoryRequest {
                source,
                destination: MemoryDestination::WorkingGoal(editor_goal),
                other_store_pins: Vec::new(),
                request_id: IdempotencyKey::new("same-goal-collaborator-key").expect("fork key"),
            },
        )
        .await
        .expect("Bob same-key replay");
    assert!(bob_replay.idempotent_replay);
    assert_eq!(bob_replay.memory_id, bob_same_key.memory_id);
    let goal_fork = host
        .engine
        .fork_memory(
            &bob_auth,
            &ForkMemoryRequest {
                source,
                destination: MemoryDestination::WorkingGoal(editor_goal),
                other_store_pins: Vec::new(),
                request_id: IdempotencyKey::new("fork-editor-goal").expect("fork key"),
            },
        )
        .await
        .expect("fork into editor Goal");
    assert_eq!(goal_fork.forked_from, source);

    let fork_edges = host
        .engine
        .read_edges(
            &alice_auth,
            &EdgeReadRequest {
                filter: EdgeFilter {
                    kind: Some(EdgeKind::Reference),
                    source: Some(EntityRef::Memory(goal_fork.memory_id)),
                    target: None,
                },
                limit: 10,
                cursor: None,
            },
        )
        .await
        .expect("read fork reference edge")
        .edges;
    assert!(fork_edges.iter().any(|edge| {
        edge.kind == EdgeKind::Reference
            && edge.source.entity() == EntityRef::Memory(goal_fork.memory_id)
            && edge.target
                == proxiima_core::EdgeTargetProjection::Visible {
                    target: proxiima_core::EdgeEndpoint::memory(
                        proxiima_core::MemoryKind::Fact,
                        fact,
                    ),
                }
    }));

    let unknown_goal_fact = MemoryId::new(Uuid::now_v7());
    assert!(
        host.engine
            .derive_memory(
                &bob_auth,
                DerivedMemory::interpretation(
                    MemoryTarget::Revision(goal_fork.memory_id),
                    MemoryDestination::WorkingGoal(editor_goal),
                    "unknown hidden Goal evidence",
                    interpretation(unknown_goal_fact, "must fail"),
                ),
            )
            .await
            .is_err()
    );
    let revised_goal_fork = host
        .engine
        .derive_memory(
            &bob_auth,
            DerivedMemory::interpretation(
                MemoryTarget::Revision(goal_fork.memory_id),
                MemoryDestination::WorkingGoal(editor_goal),
                "Goal revision without evidence access",
                interpretation(fact, "retained hidden evidence"),
            ),
        )
        .await
        .expect("revise Goal fork without reading hidden Fact")
        .memory_id;
    assert_ne!(revised_goal_fork, goal_fork.memory_id);

    let mut goal_history_query = QueryRequest::readable();
    goal_history_query.entity_kind = Some(EntityKind::Perspective);
    goal_history_query.supersession = SupersessionStatus::IncludeSuperseded;
    goal_history_query.memory_ids = vec![goal_fork.memory_id, revised_goal_fork];
    let goal_history = host
        .engine
        .query(&bob_auth, &goal_history_query)
        .await
        .expect("read Goal fork history")
        .memories;
    let revised_goal_row = goal_history
        .iter()
        .find(|row| row.id == revised_goal_fork)
        .expect("revised Goal fork row");
    assert!(revised_goal_row.refs.contains(&fact));
    let revised_edges = host
        .engine
        .read_edges(
            &bob_auth,
            &EdgeReadRequest {
                filter: EdgeFilter {
                    kind: Some(EdgeKind::Reference),
                    source: Some(EntityRef::Memory(revised_goal_fork)),
                    target: None,
                },
                limit: 10,
                cursor: None,
            },
        )
        .await
        .expect("read revised fork reference edges")
        .edges;
    assert!(revised_edges.iter().any(|edge| {
        edge.kind == EdgeKind::Reference
            && edge.source.entity() == EntityRef::Memory(revised_goal_fork)
            && edge.target
                == proxiima_core::EdgeTargetProjection::Visible {
                    target: proxiima_core::EdgeEndpoint::memory(
                        proxiima_core::MemoryKind::Perspective,
                        source,
                    ),
                }
    }));

    let bound: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM proxiima_core.goal_work_binding w JOIN proxiima_core.memory_head h ON h.handle=w.memory_handle WHERE w.goal_handle=$1 AND h.handle=$2)",
    )
    .bind(editor_goal.into_inner())
    .bind(goal_fork.handle.into_inner())
    .fetch_one(&host.pool)
    .await
    .expect("goal binding");
    assert!(bound);

    let viewer_goal = create_goal(&host, &alice_auth, alice_owner, "viewer-destination").await;
    host.engine
        .grant_goal_access(
            &alice_auth,
            &GoalAudienceGrantInput {
                goal: viewer_goal,
                subject: bob.into(),
                role: Role::viewer().with_goals(proxiima_core::GoalAccess::Reads),
                expires_at: None,
            },
        )
        .await
        .expect("grant viewer");
    host.engine
        .publish_to_goal(
            &alice_auth,
            &GoalPublicationInput {
                goal: viewer_goal,
                memory: source,
                permitted_use: PublicationUse::Fork,
            },
        )
        .await
        .expect("publish viewer goal source");
    assert!(
        host.engine
            .fork_memory(
                &bob_auth,
                &ForkMemoryRequest {
                    source,
                    destination: MemoryDestination::WorkingGoal(viewer_goal),
                    other_store_pins: Vec::new(),
                    request_id: IdempotencyKey::new("fork-viewer-goal").expect("fork key"),
                },
            )
            .await
            .is_err()
    );
    let fork_successor =
        erase_grounding_and_clean_fork(&host, &alice_auth, &bob_auth, fact, revised_fork).await;

    // Exercise the real owner inverse over the complete core+example
    // composition. The source owner disappears; foreign-owned fork rows and
    // their provenance do not.
    let mut registry = SpiiceRegistry::new();
    proxiima_example::ExampleSpiice::register(&mut registry).expect("example registry");
    let registry = registry.freeze_or_panic_for_tests();
    let pg = example_engine::storage_over(host.db.runtime_url(), host.db.platform_url(), &registry)
        .await;
    let surfaces = OwnerSurfaces::for_registry(&registry);
    let erase_auth = EraseAuthorization::new_for_tests(OwnerEraseTarget::PersonalOwner {
        user_id: alice,
        drop_event_id: "cross-owner-fork-alice-erase".into(),
    });
    pg.erase_personal_owner(&erase_auth, alice, &surfaces)
        .await
        .expect("authorized Alice owner erase");
    drop(pg);

    for memory in [source, source_two] {
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM proxiima_core.memory WHERE t = $1)")
                .bind(memory.into_inner())
                .fetch_one(&host.pool)
                .await
                .expect("source memory existence");
        assert!(
            !exists,
            "Alice source Perspective survives owner erase: {memory:?}"
        );
    }
    let publications: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM proxiima_core.goal_memory_publication
          WHERE source_owner = $1",
    )
    .bind(alice_owner.into_inner())
    .fetch_one(&host.pool)
    .await
    .expect("source publication count");
    assert_eq!(publications, 0, "Alice publications survive owner erase");

    let (fork_body, fork_anchor): (String, Uuid) = sqlx::query_as(
        "SELECT i.claim, m.forked_from
           FROM proxiima_core.memory m
           JOIN proxiima_core.interpretation_v1 i ON i.t = m.t
          WHERE m.t = $1 AND m.owner_id = $2",
    )
    .bind(owner_fork.memory_id.into_inner())
    .bind(bob_owner.into_inner())
    .fetch_one(&host.pool)
    .await
    .expect("Bob fork survives Alice erase");
    assert_eq!(fork_body, "same payload");
    assert_eq!(fork_anchor, source.into_inner());
    // The surviving fork names its erased source only through `forked_from`
    // (#671): Bob learns it was erased, not that it is unreadable.
    let successor_targets: Vec<_> = host
        .engine
        .read_edges(
            &bob_auth,
            &EdgeReadRequest {
                filter: EdgeFilter {
                    kind: Some(EdgeKind::Reference),
                    source: Some(EntityRef::Memory(fork_successor)),
                    target: None,
                },
                limit: 10,
                cursor: None,
            },
        )
        .await
        .expect("read surviving fork edges")
        .edges
        .into_iter()
        .map(|edge| edge.target)
        .collect();
    assert!(
        successor_targets.contains(&proxiima_core::EdgeTargetProjection::Erased),
        "{successor_targets:?}"
    );

    for memory in [goal_fork.memory_id, revised_goal_fork] {
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM proxiima_core.memory WHERE t = $1)")
                .bind(memory.into_inner())
                .fetch_one(&host.pool)
                .await
                .expect("Goal fork existence");
        assert!(
            !exists,
            "Alice-owned Goal work copy survives erase: {memory:?}"
        );
    }
    host.pool.close().await;
}

/// #677: a fork made under a host read set keeps it as `read` pins, as
/// every other memory write does.
#[tokio::test(flavor = "multi_thread")]
async fn a_fork_keeps_the_host_read_set() {
    let host = ExampleEngine::new("proxiima_memory_fork_reads", |_| {}).await;
    let user = UserId::new(Uuid::now_v7());
    let owner = OwnerId::from(user);
    let authz = direct(user);
    let notebook = host.notebook(&owner).await;
    let note = |key: &'static str| NoteV1 {
        notebook_id: notebook,
        key: key.into(),
        body: key.into(),
        written_at: time::OffsetDateTime::now_utc(),
    };
    let mut unit = host.engine.unit_of_work(&authz).await.expect("open unit");
    let subject = unit
        .ingest_fact(FactWrite::new(owner, "fork", &note("subject")))
        .await
        .expect("fact")
        .memory_id;
    let seen = unit
        .ingest_fact(FactWrite::new(owner, "fork", &note("seen")))
        .await
        .expect("fact")
        .memory_id;
    let source = unit
        .derive_memory(DerivedMemory::interpretation(
            MemoryTarget::Series(SeriesHandle::new(Uuid::now_v7())),
            owner,
            "source perspective",
            interpretation(subject, "source"),
        ))
        .await
        .expect("perspective")
        .memory_id;
    unit.commit().await.expect("commit source");
    let reading = authz
        .clone()
        .with_read_set(
            // The session read the memory it forks: the fork anchor already
            // names it, so it is stored once, as that.
            ReadSet::new([
                ReadPin::Local {
                    memory: seen,
                    space: owner,
                },
                ReadPin::Local {
                    memory: source,
                    space: owner,
                },
            ])
            .expect("read set"),
        )
        .expect("the read set binds");
    let forked = host
        .engine
        .fork_memory(
            &reading,
            &ForkMemoryRequest {
                source,
                destination: MemoryDestination::Owner(owner),
                other_store_pins: Vec::new(),
                request_id: IdempotencyKey::new("fork-reads").expect("key"),
            },
        )
        .await
        .expect("fork");
    let reads: Vec<Uuid> =
        sqlx::query_scalar("SELECT reads FROM proxiima_core.memory WHERE t = $1")
            .bind(forked.memory_id.into_inner())
            .fetch_one(&host.pool)
            .await
            .expect("fork reads");
    assert_eq!(reads, [seen.into_inner()]);
    host.pool.close().await;
}

// ---- fork against an in-flight owner erase ----------------------------------

/// Backends holding (`granted`) or waiting for (`!granted`) the owner's fence
/// in `mode`.
async fn fence_locks(pool: &sqlx::PgPool, owner: OwnerId, mode: &str, granted: bool) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*)::bigint FROM pg_locks l,
                LATERAL (SELECT hashtextextended('proxiima-owner-fence:' || $1::text, 0) AS key) k
          WHERE l.locktype = 'advisory' AND l.granted = $2 AND l.mode = $3
            AND l.classid::bigint = ((k.key >> 32) & 4294967295)
            AND l.objid::bigint = (k.key & 4294967295)",
    )
    .bind(owner.into_inner())
    .bind(granted)
    .bind(mode)
    .fetch_one(pool)
    .await
    .expect("fence probe")
}

async fn object_key_waiters(pool: &sqlx::PgPool, object_key: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*)::bigint FROM pg_locks l,
                LATERAL (SELECT hashtextextended('proxiima-object-key:' || $1, 0) AS key) k
          WHERE l.locktype = 'advisory' AND NOT l.granted
            AND l.classid::bigint = ((k.key >> 32) & 4294967295)
            AND l.objid::bigint = (k.key & 4294967295)",
    )
    .bind(object_key)
    .fetch_one(pool)
    .await
    .expect("object key probe")
}

async fn advisory_waiters(pool: &sqlx::PgPool) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*)::bigint FROM pg_locks
          WHERE locktype = 'advisory' AND NOT granted
            AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
    )
    .fetch_one(pool)
    .await
    .expect("advisory waiter probe")
}

async fn eventually<F, Fut>(what: &str, mut probe: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    tokio::time::timeout(std::time::Duration::from_mins(1), async {
        while !probe().await {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

struct ForkRace {
    host: std::sync::Arc<ExampleEngine>,
    source: CitedAbstraction,
    alice: UserId,
    bob_auth: AuthzContext,
    bob_owner: OwnerId,
    erase: std::sync::Arc<proxiima_storage_pg::PgStorage>,
    surfaces: OwnerSurfaces,
}

impl ForkRace {
    async fn new(prefix: &str) -> Self {
        let host = std::sync::Arc::new(ExampleEngine::new(prefix, |_| {}).await);
        let alice = UserId::new(Uuid::now_v7());
        let bob = UserId::new(Uuid::now_v7());
        let alice_auth = direct(alice);
        let source = cited_abstraction_source(&host, &alice_auth, OwnerId::from(alice)).await;
        publish_cited_fork(&host, &alice_auth, source.memory, bob).await;
        let mut registry = SpiiceRegistry::new();
        proxiima_example::ExampleSpiice::register(&mut registry).expect("example registry");
        let registry = registry.freeze_or_panic_for_tests();
        let erase =
            example_engine::storage_over(host.db.runtime_url(), host.db.platform_url(), &registry)
                .await;
        Self {
            host,
            source,
            alice,
            bob_auth: direct(bob),
            bob_owner: OwnerId::from(bob),
            erase: std::sync::Arc::new(erase),
            surfaces: OwnerSurfaces::for_registry(&registry),
        }
    }

    fn fork(
        &self,
    ) -> tokio::task::JoinHandle<
        Result<proxiima_core::ForkMemoryOutcome, proxiima_core::ProtocolError>,
    > {
        let host = self.host.clone();
        let auth = self.bob_auth.clone();
        let request = ForkMemoryRequest {
            source: self.source.memory,
            destination: MemoryDestination::Owner(self.bob_owner),
            other_store_pins: Vec::new(),
            request_id: IdempotencyKey::new("fork-vs-erase").expect("fork key"),
        };
        tokio::spawn(async move { host.engine.fork_memory(&auth, &request).await })
    }

    fn erase_alice(
        &self,
    ) -> tokio::task::JoinHandle<
        Result<proxiima_core::owner_inverse::OwnerEraseOutcome, proxiima_core::StorageError>,
    > {
        let (pg, surfaces, alice) = (self.erase.clone(), self.surfaces.clone(), self.alice);
        tokio::spawn(async move {
            let auth = EraseAuthorization::new_for_tests(OwnerEraseTarget::PersonalOwner {
                user_id: alice,
                drop_event_id: "fork-vs-erase".into(),
            });
            pg.erase_personal_owner(&auth, alice, &surfaces).await
        })
    }

    fn alice_owner(&self) -> OwnerId {
        OwnerId::from(self.alice)
    }

    async fn mounts(&self) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*)::bigint FROM proxiima_core.blob_uploads WHERE mounted_from_upload_id = $1",
        )
        .bind(self.source.upload)
        .fetch_one(&self.host.pool)
        .await
        .expect("mount count")
    }

    async fn owed_to_purge(&self) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*)::bigint FROM proxiima_core.cold_purge_pending WHERE object_key = $1",
        )
        .bind(format!("objects/{}", self.source.upload))
        .fetch_one(&self.host.pool)
        .await
        .expect("purge debt")
    }
}

/// A fork from an owner being erased waits on that owner's fence, then finds
/// nothing to mount.
#[tokio::test(flavor = "multi_thread")]
async fn a_fork_from_an_owner_being_erased_waits_and_finds_nothing() {
    let race = ForkRace::new("proxiima_fork_vs_erase_a").await;
    let pool = &race.host.pool;
    let mut gate = pool.begin().await.expect("gate");
    sqlx::query("SELECT t FROM proxiima_core.memory WHERE owner_id = $1 LIMIT 1 FOR NO KEY UPDATE")
        .bind(race.alice_owner().into_inner())
        .fetch_one(&mut *gate)
        .await
        .expect("park the erase on a row");
    let erase = race.erase_alice();
    eventually("the erase to hold the fence", || async {
        fence_locks(pool, race.alice_owner(), "ExclusiveLock", true).await == 1
    })
    .await;
    let fork = race.fork();
    eventually("the fork to wait on the source owner's fence", || async {
        fence_locks(pool, race.alice_owner(), "ShareLock", false).await >= 1
    })
    .await;
    gate.rollback().await.expect("release the erase");
    erase.await.expect("join").expect("the erase completes");
    assert!(
        fork.await.expect("join").is_err(),
        "the source is gone, so there is nothing to fork"
    );
    assert_eq!(race.mounts().await, 0, "nothing was mounted");
}

/// An erase of the source owner queued behind a fork waits for it; the
/// mounted object survives for the forking owner.
#[tokio::test(flavor = "multi_thread")]
async fn an_owner_erase_waits_for_a_fork_and_the_mounted_object_survives() {
    let race = ForkRace::new("proxiima_fork_vs_erase_b").await;
    let pool = &race.host.pool;
    let object_key = format!("objects/{}", race.source.upload);
    // Park the fork on the object key, after it took its fences.
    let mut barrier = pool.begin().await.expect("barrier");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('proxiima-object-key:' || $1, 0))")
        .bind(&object_key)
        .execute(&mut *barrier)
        .await
        .expect("hold the object key");
    let fork = race.fork();
    eventually("the fork to wait on the object key", || async {
        object_key_waiters(pool, &object_key).await >= 1
    })
    .await;
    let erase = race.erase_alice();
    // The erase queues at its first advisory lock the fork holds (the
    // owner-kind lock, taken before the fence): the fork's wait on the object
    // key and the erase's wait are the two ungranted advisory locks.
    eventually("the erase to queue behind the fork", || async {
        advisory_waiters(pool).await >= 2
    })
    .await;
    barrier.rollback().await.expect("release the fork");
    fork.await.expect("join").expect("the fork completes");
    erase.await.expect("join").expect("the erase completes");
    assert_eq!(race.mounts().await, 1, "the forking owner's mount stays");
    assert_eq!(
        race.owed_to_purge().await,
        0,
        "the object another owner's row names is not owed to purge"
    );
}

// ---- fork revision against a purge and an owner erase -----------------------

/// Backends holding (`granted`) or waiting for (`!granted`) the owner's
/// embedding route revision lock in `mode`.
async fn route_locks(pool: &sqlx::PgPool, owner: OwnerId, mode: &str, granted: bool) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*)::bigint FROM pg_locks l,
                LATERAL (SELECT hashtextextended('proxiima-embedding-route-rev:' || $1::text, 0)
                           AS key) k
          WHERE l.locktype = 'advisory' AND l.granted = $2 AND l.mode = $3
            AND l.classid::bigint = ((k.key >> 32) & 4294967295)
            AND l.objid::bigint = (k.key & 4294967295)",
    )
    .bind(owner.into_inner())
    .bind(granted)
    .bind(mode)
    .fetch_one(pool)
    .await
    .expect("route lock probe")
}

/// A person's Fact and their fork of an interpretation of it.
struct Forked {
    authz: AuthzContext,
    owner: OwnerId,
    fact: MemoryId,
    fork: MemoryId,
}

impl Forked {
    /// A new version of the fork, written beside the test.
    fn revise(
        &self,
        host: &ExampleEngine,
    ) -> tokio::task::JoinHandle<Result<DerivedMemoryOutcome, ProtocolError>> {
        let (engine, authz) = (host.engine.clone(), self.authz.clone());
        let revision = DerivedMemory::interpretation(
            MemoryTarget::Revision(self.fork),
            self.owner,
            "revised fork",
            interpretation(self.fact, "revised"),
        );
        tokio::spawn(async move { engine.derive_memory(&authz, revision).await })
    }
}

async fn forked_perspective(host: &ExampleEngine) -> Forked {
    let user = UserId::new(Uuid::now_v7());
    let owner = OwnerId::from(user);
    let authz = direct(user);
    let notebook = host.notebook(&owner).await;
    let mut unit = host.engine.unit_of_work(&authz).await.expect("open unit");
    let fact = unit
        .ingest_fact(FactWrite::new(
            owner,
            "fork-revision",
            &NoteV1 {
                notebook_id: notebook,
                key: "source".into(),
                body: "source evidence".into(),
                written_at: time::OffsetDateTime::now_utc(),
            },
        ))
        .await
        .expect("fact")
        .memory_id;
    let source = unit
        .derive_memory(DerivedMemory::interpretation(
            MemoryTarget::Series(SeriesHandle::new(Uuid::now_v7())),
            owner,
            "source perspective",
            interpretation(fact, "source"),
        ))
        .await
        .expect("perspective")
        .memory_id;
    unit.commit().await.expect("commit source");
    let fork = host
        .engine
        .fork_memory(
            &authz,
            &ForkMemoryRequest {
                source,
                destination: MemoryDestination::Owner(owner),
                other_store_pins: Vec::new(),
                request_id: IdempotencyKey::new("fork-revision-route-order").expect("fork key"),
            },
        )
        .await
        .expect("fork");
    Forked {
        authz,
        owner,
        fact,
        fork: fork.memory_id,
    }
}

/// A standalone revision of a fork takes its Owner's route revision lock
/// before it takes the owner fence or locks the fork it revises. A purge
/// holds the route revision lock exclusively and then acquires the owner
/// fence and locks the Owner's rows (`Proxiima.SchemaEvolution.eraseFenceOrder`);
/// the held lock here stands in for it. Because the waiting revision holds
/// neither the owner fence nor any lock on the fork, the purge takes both
/// without waiting while the revision still waits, and once the purge
/// releases its locks the revision completes. A revision that locked the
/// fork `FOR SHARE` or took the owner fence first would block the purge
/// while waiting on the purge's route lock: a deadlock.
#[tokio::test(flavor = "multi_thread")]
async fn a_fork_revision_waits_on_its_route_lock_before_it_locks_the_fork() {
    let host = ExampleEngine::new("proxiima_fork_revision_route_order", |_| {}).await;
    let forked = forked_perspective(&host).await;
    let (owner, fork) = (forked.owner, forked.fork);

    let mut purge = host.pool.begin().await.expect("purge stand-in");
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('proxiima-embedding-route-rev:' || $1::text, 0))",
    )
    .bind(owner.into_inner())
    .execute(&mut *purge)
    .await
    .expect("hold the owner's route revision lock");
    let revision = forked.revise(&host);
    eventually(
        "the revision to wait on the route revision lock",
        || async { route_locks(&host.pool, owner, "ShareLock", false).await == 1 },
    )
    .await;

    let fence_acquired: bool = sqlx::query_scalar(
        "SELECT pg_try_advisory_xact_lock(hashtextextended('proxiima-owner-fence:' || $1::text, 0))",
    )
    .bind(owner.into_inner())
    .fetch_one(&mut *purge)
    .await
    .expect("probe owner fence");
    assert!(
        fence_acquired,
        "waiting revision must not hold the owner fence before its route revision lock"
    );
    let fork_handle: Uuid = sqlx::query_scalar(
        "SELECT handle FROM proxiima_core.memory WHERE t = $1 FOR UPDATE NOWAIT",
    )
    .bind(fork.into_inner())
    .fetch_one(&mut *purge)
    .await
    .expect("waiting revision must not lock the fork version row before its route lock");
    let head_locked: i32 = sqlx::query_scalar(
        "SELECT 1 FROM proxiima_core.memory_head WHERE handle = $1 FOR UPDATE NOWAIT",
    )
    .bind(fork_handle)
    .fetch_one(&mut *purge)
    .await
    .expect("waiting revision must not lock the fork head row before its route lock");
    assert_eq!(head_locked, 1);
    assert_eq!(
        route_locks(&host.pool, owner, "ShareLock", false).await,
        1,
        "the revision still waits behind the purge"
    );

    purge.rollback().await.expect("release the purge stand-in");
    let revised = revision
        .await
        .expect("join")
        .expect("the revision commits once the purge releases the route lock");
    assert_ne!(revised.memory_id, fork);
    host.pool.close().await;
}

/// A forget of a fork holds its series and then waits for its row. A revision
/// of the fork that waits for the series holds no lock on the row, so the
/// forget goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_fork_revision_waits_for_the_series_before_it_locks_the_fork() {
    let host = ExampleEngine::new("proxiima_fork_revision_series_order", |_| {}).await;
    let forked = forked_perspective(&host).await;
    let fork = forked.fork;
    let mut forget = host.pool.begin().await.expect("forget stand-in");
    let hold = "SELECT pg_advisory_xact_lock(proxiima_core.memory_handle_lock_key(handle))
                  FROM proxiima_core.memory WHERE t = $1";
    sqlx::query(hold)
        .bind(fork.into_inner())
        .execute(&mut *forget)
        .await
        .expect("hold the fork's series");
    let revision = forked.revise(&host);
    eventually("the revision to wait on the series", || async {
        let waiting = "SELECT count(*) FROM pg_locks l JOIN pg_database d ON d.oid = l.database
                        WHERE d.datname = current_database() AND l.locktype = 'advisory'
                          AND NOT l.granted";
        let waiting = sqlx::query_scalar::<_, i64>(waiting);
        waiting.fetch_one(&host.pool).await.expect("lock probe") == 1
    })
    .await;
    sqlx::query("SELECT 1 FROM proxiima_core.memory WHERE t = $1 FOR UPDATE NOWAIT")
        .bind(fork.into_inner())
        .execute(&mut *forget)
        .await
        .expect("the waiting revision leaves the row free");
    forget.rollback().await.expect("release the series");
    let revised = revision.await.expect("join").expect("the revision goes on");
    assert_ne!(revised.memory_id, fork);
    host.pool.close().await;
}

/// A revision that found the fork live and stores after a forget of it committed
/// counts as written before the forget. It names what the fork was made from,
/// though the head that says so is hidden by then.
#[tokio::test(flavor = "multi_thread")]
async fn a_fork_revision_that_meets_a_forget_keeps_the_forks_source() {
    let host = ExampleEngine::new("proxiima_fork_revision_meets_forget", |_| {}).await;
    let forked = forked_perspective(&host).await;
    let source = "SELECT forked_from FROM proxiima_core.memory WHERE t = $1";
    let source = sqlx::query_scalar::<_, Option<Uuid>>(source);
    let made_from = source
        .bind(forked.fork.into_inner())
        .fetch_one(&host.pool)
        .await
        .expect("the fork's source");
    assert!(made_from.is_some());
    let mut forget = host.pool.begin().await.expect("forget stand-in");
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('proxiima-owner-fence:' || $1::text, 0))",
    )
    .bind(forked.owner.into_inner())
    .execute(&mut *forget)
    .await
    .expect("hold the owner fence");
    let revision = forked.revise(&host);
    eventually("the revision to wait on the owner fence", || async {
        let waiting = "SELECT count(*) FROM pg_locks l JOIN pg_database d ON d.oid = l.database
                        WHERE d.datname = current_database() AND l.locktype = 'advisory'
                          AND NOT l.granted";
        let waiting = sqlx::query_scalar::<_, i64>(waiting);
        waiting.fetch_one(&host.pool).await.expect("lock probe") == 1
    })
    .await;
    sqlx::query("UPDATE proxiima_core.memory SET forgotten_at = now() WHERE t = $1")
        .bind(forked.fork.into_inner())
        .execute(&mut *forget)
        .await
        .expect("forget the fork");
    forget.commit().await.expect("the forget commits");
    let revised = revision.await.expect("join");
    let revised = revised.expect("the revision goes on");
    assert_ne!(revised.memory_id, forked.fork);
    let kept = "SELECT forked_from FROM proxiima_core.memory WHERE t = $1";
    let kept = sqlx::query_scalar::<_, Option<Uuid>>(kept);
    let kept = kept.bind(revised.memory_id.into_inner());
    assert_eq!(
        kept.fetch_one(&host.pool).await.expect("the revision"),
        made_from
    );
    host.pool.close().await;
}

/// A write into the series of a fork whose only version is forgotten names what
/// the fork was made from, as every version of it does (`Causa.ForkAnchorAligned`).
#[tokio::test]
async fn a_version_written_after_the_fork_was_forgotten_keeps_its_source() {
    let host = ExampleEngine::new("proxiima_fork_series_after_forget", |_| {}).await;
    let forked = forked_perspective(&host).await;
    let (series, made_from): (Uuid, Option<Uuid>) =
        sqlx::query_as("SELECT handle, forked_from FROM proxiima_core.memory WHERE t = $1")
            .bind(forked.fork.into_inner())
            .fetch_one(&host.pool)
            .await
            .expect("the fork");
    assert!(made_from.is_some());
    let engine = &host.engine;
    engine
        .forget_memory(&forked.authz, forked.owner, forked.fork)
        .await
        .expect("forget the fork");
    let scope = KeyScope::Perspective;
    let written = DerivedMemory::interpretation(
        MemoryTarget::Series(SeriesHandle::new(series)),
        forked.owner,
        "written anew",
        interpretation(forked.fact, "written anew"),
    )
    .request_key(RequestKey::new(
        scope,
        IdempotencyKey::new("written-anew").expect("key"),
        ContentFingerprint::builder(scope)
            .text("body", "written anew")
            .build(),
    ));
    let written = engine.derive_memory(&forked.authz, written).await;
    let written = written.expect("a new version of the series").memory_id;
    assert_ne!(written, forked.fork);
    let kept: Option<Uuid> =
        sqlx::query_scalar("SELECT forked_from FROM proxiima_core.memory WHERE t = $1")
            .bind(written.into_inner())
            .fetch_one(&host.pool)
            .await
            .expect("the new version");
    assert_eq!(kept, made_from);
    host.pool.close().await;
}
