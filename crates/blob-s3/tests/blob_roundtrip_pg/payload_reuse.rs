//! Identical verified bytes uploaded again by one owner into one object
//! store attach to the payload they already have
//! (`Proxiima.Citations.reuseAction`), and the redundant object is owed in
//! the commit that gives it up. Each case runs in a bucket of its own, so
//! object counts are exact.

use super::implied_keys::{Fixture, fixture_in_own_bucket, versions_left};
use super::*;

/// One receipt as reuse leaves it.
#[derive(Debug, PartialEq, Eq, sqlx::FromRow)]
struct Receipt {
    upload_id: Uuid,
    filename: String,
    object_key: String,
    mounted_from_upload_id: Option<Uuid>,
    reused_here: Option<bool>,
    object_store: String,
}

async fn receipts(pool: &sqlx::PgPool) -> Vec<Receipt> {
    sqlx::query_as(
        "SELECT upload_id, filename, object_key, mounted_from_upload_id, reused_here, object_store
           FROM proxiima_core.blob_uploads ORDER BY upload_id",
    )
    .fetch_all(pool)
    .await
    .expect("receipts")
}

/// Prepare, PUT and complete one upload of `body` named `filename` through
/// the engine with `service`.
pub(super) async fn upload_with(
    f: &Fixture,
    service: &CitedBlobService,
    ctx: &AuthzContext,
    owner: OwnerId,
    filename: &str,
    body: &'static [u8],
) -> (Uuid, UploadCompleted) {
    let (upload_id, _) = prepare_and_put_upload(
        &f.pool,
        &f.store,
        &f.config,
        ctx,
        owner,
        filename,
        "application/pdf",
        body,
    )
    .await;
    let completed = Engine::new_or_panic_for_tests(
        SpiiceRegistry::new().freeze_or_panic_for_tests(),
        Arc::new(f.pg.clone()).storage_ports(),
    )
    .complete_upload_as_fact(service, ctx, owner, &upload_id, &[])
    .await
    .expect("upload completes");
    (Uuid::parse_str(&upload_id).expect("upload id"), completed)
}

pub(super) fn service_of(store: &CitedBlobStore) -> CitedBlobService {
    CitedBlobService::new(Arc::new(store.clone()))
}

pub(super) async fn read_bytes(
    f: &Fixture,
    ctx: &AuthzContext,
    owner: OwnerId,
    cited: &str,
) -> Vec<u8> {
    f.store
        .open_verified(
            ctx,
            owner,
            Uuid::parse_str(cited).expect("cited object id"),
            NonZeroU64::new(1 << 20).expect("nonzero"),
        )
        .await
        .expect("the read opens")
        .collect()
        .await
        .expect("verified read")
        .bytes
}

/// Two identical uploads by one owner into one store: one upload Fact (the
/// second completion replays it), two receipts with their own names, one
/// live payload, and a debt on the second upload's own object before the
/// drain; one object after it. The file reads through to the end before
/// and after, and a delivery target authorized before the second upload
/// still names a key that holds the bytes.
#[tokio::test]
#[ignore = "needs the S3 lane: set PROXIIMA_S3_*"]
async fn two_identical_uploads_share_one_payload() {
    let f = fixture_in_own_bucket().await;
    let body: &'static [u8] = b"one file, uploaded twice";
    let service = service_of(&f.store);
    let (first, a) = upload_with(&f, &service, &f.ctx, f.owner, "first.pdf", body).await;
    let cited = a.blob.cited_object_id.clone();
    let early = authorize_owner_delivery(
        &f.store,
        &f.ctx,
        f.owner,
        Uuid::parse_str(&cited).expect("cited"),
    )
    .await
    .expect("delivery before the second upload");

    let (second, b) = upload_with(&f, &service, &f.ctx, f.owner, "second.pdf", body).await;
    assert_eq!(b.fact.memory_id, a.fact.memory_id, "one upload Fact");
    assert!(b.blob.idempotent_replay, "the second completion replays it");
    assert_eq!(b.blob.cited_object_id, cited, "one cited file");
    assert_eq!(b.blob.filename, "second.pdf");

    let own = format!("objects/{second}");
    let kept = format!("objects/{first}");
    let store_id = f.store.store_id().as_str().to_owned();
    assert_eq!(
        receipts(&f.pool).await,
        vec![
            Receipt {
                upload_id: first,
                filename: "first.pdf".into(),
                object_key: kept.clone(),
                mounted_from_upload_id: None,
                reused_here: None,
                object_store: store_id.clone(),
            },
            Receipt {
                upload_id: second,
                filename: "second.pdf".into(),
                object_key: kept.clone(),
                mounted_from_upload_id: Some(first),
                reused_here: Some(true),
                object_store: store_id,
            },
        ]
    );
    assert_eq!(
        f.owed_keys().await,
        vec![own.clone()],
        "the given-up object is owed"
    );
    assert_eq!(
        versions_left(&f.config, &own).await,
        1,
        "staged before the drain"
    );
    assert_eq!(read_bytes(&f, &f.ctx, f.owner, &cited).await, body);

    let drained = f.drain().await;
    assert_eq!((drained.purged, drained.failed), (1, 0));
    assert_eq!(
        versions_left(&f.config, &own).await,
        0,
        "one object after the drain"
    );
    assert_eq!(versions_left(&f.config, &kept).await, 1);
    assert_eq!(read_bytes(&f, &f.ctx, f.owner, &cited).await, body);
    assert_eq!(
        early.object_key, kept,
        "a key handed out earlier still holds the bytes"
    );
    f.finish().await;
}

/// The same bytes reach two owners, and one owner's two object stores:
/// each keeps its own payload. Neither receipt names the other's store, and
/// a drain of one store leaves the other's object.
#[tokio::test]
#[ignore = "needs the S3 lane: set PROXIIMA_S3_*"]
async fn reuse_stays_within_one_owner_and_one_store() {
    let f = fixture_in_own_bucket().await;
    let body: &'static [u8] = b"shared bytes, private payloads";
    let service = service_of(&f.store);
    let (first, _) = upload_with(&f, &service, &f.ctx, f.owner, "mine.pdf", body).await;

    // Another owner, same store.
    let other = OwnerId::from(UserId::new(Uuid::now_v7()));
    let other_ctx = proxiima_core::test_fixtures::authenticated_context(
        AuthzContext::single_owner(&other, AuthPath::HostBearer),
    );
    let (theirs, _) = upload_with(&f, &service, &other_ctx, other, "theirs.pdf", body).await;

    // The same owner, a second store over the same database.
    let second_config = S3RuntimeConfig {
        bucket: format!("prx-own-{}", Uuid::now_v7().simple()),
        ..f.config.clone()
    };
    second_config
        .client()
        .create_bucket()
        .bucket(&second_config.bucket)
        .send()
        .await
        .expect("second bucket");
    let second_store = CitedBlobStore::new(
        f.pg.clone_pool_for_backend(),
        second_config.clone(),
        f.pg.platform_scope_for_host(),
    )
    .expect("second store");
    assert_ne!(second_store.store_id(), f.store.store_id());
    let (prepared, _) = prepare_and_put_upload(
        &f.pool,
        &second_store,
        &second_config,
        &f.ctx,
        f.owner,
        "elsewhere.pdf",
        "application/pdf",
        body,
    )
    .await;
    let elsewhere = Uuid::parse_str(&prepared).expect("upload id");
    Engine::new_or_panic_for_tests(
        SpiiceRegistry::new().freeze_or_panic_for_tests(),
        Arc::new(f.pg.clone()).storage_ports(),
    )
    .complete_upload_as_fact(&service_of(&second_store), &f.ctx, f.owner, &prepared, &[])
    .await
    .expect("second store completes");

    let rows = receipts(&f.pool).await;
    assert_eq!(rows.len(), 3);
    for row in &rows {
        assert_eq!(row.mounted_from_upload_id, None, "{row:?}");
        assert_eq!(row.reused_here, None, "{row:?}");
        assert_eq!(row.object_key, format!("objects/{}", row.upload_id));
    }
    let store_of = |id: Uuid| {
        rows.iter()
            .find(|row| row.upload_id == id)
            .map(|row| row.object_store.clone())
            .expect("row")
    };
    assert_eq!(store_of(first), store_of(theirs));
    assert_eq!(store_of(elsewhere), second_store.store_id().as_str());
    assert!(f.owed_keys().await.is_empty(), "nothing given up");

    let drained = f.drain().await;
    assert_eq!(drained.remaining(), 0);
    assert_eq!(
        versions_left(&f.config, &format!("objects/{first}")).await,
        1
    );
    assert_eq!(
        versions_left(&f.config, &format!("objects/{theirs}")).await,
        1
    );
    assert_eq!(
        versions_left(&second_config, &format!("objects/{elsewhere}")).await,
        1,
        "the other store's payload stays"
    );
    f.finish().await;
}

/// What a holder cap bounds for an owner, counted from the live rows.
async fn holdings(f: &Fixture, owner: OwnerId) -> proxiima_storage_pg::HolderHoldings {
    let rows = proxiima_storage_pg::holder_holdings(&f.pg.platform_scope_for_host(), &[owner])
        .await
        .expect("holdings");
    assert_eq!(rows.len(), 1, "{rows:?}");
    rows[0].1
}

/// Quota is the same with and without reuse: one owner uploads a file
/// twice and shares its payload; another uploads the same file twice with
/// the first object gone, so the second keeps its own. Their holdings are
/// equal.
#[tokio::test]
#[ignore = "needs the S3 lane: set PROXIIMA_S3_*"]
async fn reuse_leaves_quota_unchanged() {
    let f = fixture_in_own_bucket().await;
    let body: &'static [u8] = b"quota counts files, not objects";
    let service = service_of(&f.store);
    upload_with(&f, &service, &f.ctx, f.owner, "a.pdf", body).await;
    upload_with(&f, &service, &f.ctx, f.owner, "b.pdf", body).await;

    let other = OwnerId::from(UserId::new(Uuid::now_v7()));
    let other_ctx = proxiima_core::test_fixtures::authenticated_context(
        AuthzContext::single_owner(&other, AuthPath::HostBearer),
    );
    let (first, _) = upload_with(&f, &service, &other_ctx, other, "a.pdf", body).await;
    f.config
        .client()
        .delete_object()
        .bucket(&f.config.bucket)
        .key(format!("objects/{first}"))
        .send()
        .await
        .expect("the first payload goes");
    let (second, _) = upload_with(&f, &service, &other_ctx, other, "b.pdf", body).await;
    let rows = receipts(&f.pool).await;
    let kept_own = rows
        .iter()
        .find(|row| row.upload_id == second)
        .expect("row");
    assert_eq!(
        kept_own.reused_here, None,
        "a missing payload is not reused"
    );

    let shared = holdings(&f, f.owner).await;
    assert_eq!(
        (shared.memories, shared.cited_bytes),
        (1, u64::try_from(body.len()).expect("length")),
        "one upload Fact citing one file"
    );
    assert_eq!(shared, holdings(&f, other).await);
    f.finish().await;
}

/// A stage that proposes through `proposer`, which may differ from the
/// store that stages, then blocks until `peers` stages have proposed, and
/// counts the proposals made again. A holding stage blocks a second time,
/// so a peer can act on its proposal in between ([`Self::meet`]). Refreshes
/// may wait in rounds, and the next finish may fail after its completion
/// committed.
pub(super) struct BarrierPort {
    inner: CitedBlobStore,
    proposer: CitedBlobStore,
    barrier: tokio::sync::Barrier,
    pub(super) refreshes: AtomicUsize,
    hold: bool,
    /// Each round's last refresh, counted from the first, and its barrier.
    refresh_rounds: Vec<(usize, tokio::sync::Barrier)>,
    fail_next_finish: std::sync::atomic::AtomicBool,
}

impl BarrierPort {
    pub(super) fn new(inner: &CitedBlobStore, proposer: CitedBlobStore, peers: usize) -> Self {
        Self {
            inner: inner.clone(),
            proposer,
            barrier: tokio::sync::Barrier::new(peers),
            refreshes: AtomicUsize::new(0),
            hold: false,
            refresh_rounds: Vec::new(),
            fail_next_finish: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub(super) fn holding(mut self) -> Self {
        self.hold = true;
        self
    }

    /// Meet a stage at its barrier, as one of its `peers`.
    pub(super) async fn meet(&self) {
        self.barrier.wait().await;
    }

    /// Refreshes wait in rounds of `sizes`, each until all of its round
    /// have proposed.
    fn in_refresh_rounds(mut self, sizes: &[usize]) -> Self {
        let mut end = 0;
        self.refresh_rounds = sizes
            .iter()
            .map(|&size| {
                end += size;
                (end, tokio::sync::Barrier::new(size))
            })
            .collect();
        self
    }

    fn failing_next_finish(self) -> Self {
        self.fail_next_finish.store(true, Ordering::SeqCst);
        self
    }

    fn finish_failed(&self) -> bool {
        !self.fail_next_finish.load(Ordering::SeqCst)
    }

    pub(super) fn service(self: &Arc<Self>) -> CitedBlobService {
        CitedBlobService::new(self.clone())
    }
}

#[async_trait::async_trait]
impl CitedBlobPort for BarrierPort {
    async fn prepare_upload(
        &self,
        authz: &AuthzContext,
        owner: OwnerId,
        filename: &str,
        mime: &str,
        byte_len: u64,
    ) -> Result<CitedBlobUploadPrepared, StorageError> {
        CitedBlobPort::prepare_upload(&self.inner, authz, owner, filename, mime, byte_len).await
    }

    async fn stage_upload(
        &self,
        authz: &AuthzContext,
        owner: OwnerId,
        upload_id: &str,
    ) -> Result<CitedBlobStaged, StorageError> {
        let mut staged = CitedBlobPort::stage_upload(&self.inner, authz, owner, upload_id).await?;
        staged.reuse =
            CitedBlobPort::propose_reuse(&self.proposer, authz, owner, upload_id).await?;
        self.barrier.wait().await;
        if self.hold {
            self.barrier.wait().await;
        }
        Ok(staged)
    }

    async fn finish_upload(
        &self,
        authz: &AuthzContext,
        owner: OwnerId,
        upload_id: &str,
        cited_object_id: Uuid,
    ) -> Result<(), StorageError> {
        if self.fail_next_finish.swap(false, Ordering::SeqCst) {
            return Err(StorageError::Unavailable(
                "the cleanup after the commit failed".into(),
            ));
        }
        CitedBlobPort::finish_upload(&self.inner, authz, owner, upload_id, cited_object_id).await
    }

    async fn propose_reuse(
        &self,
        authz: &AuthzContext,
        owner: OwnerId,
        upload_id: &str,
    ) -> Result<proxiima_core::storage_ports::ReuseProposal, StorageError> {
        let refresh = self.refreshes.fetch_add(1, Ordering::SeqCst);
        let proposal =
            CitedBlobPort::propose_reuse(&self.proposer, authz, owner, upload_id).await?;
        if let Some((_, round)) = self.refresh_rounds.iter().find(|(end, _)| refresh < *end) {
            round.wait().await;
        }
        Ok(proposal)
    }

    async fn abort_upload(
        &self,
        authz: &AuthzContext,
        owner: OwnerId,
        upload_id: &str,
    ) -> Result<CitedBlobUploadAborted, StorageError> {
        CitedBlobPort::abort_upload(&self.inner, authz, owner, upload_id).await
    }

    async fn find_held_blobs(
        &self,
        authz: &AuthzContext,
        owner: OwnerId,
        content_hashes: &[[u8; 32]],
    ) -> Result<Vec<CitedBlobHeld>, StorageError> {
        CitedBlobPort::find_held_blobs(&self.inner, authz, owner, content_hashes).await
    }
}

/// Two identical uploads both propose their own object before either
/// commits. Whichever locks the file first keeps its own; the other finds
/// that payload under its locks, proposes again once, and mounts it. One
/// Fact, one payload, one debt.
#[tokio::test]
#[ignore = "needs the S3 lane: set PROXIIMA_S3_*"]
async fn concurrent_identical_uploads_settle_on_one_payload() {
    let f = fixture_in_own_bucket().await;
    let body: &'static [u8] = b"two at once";
    let port = Arc::new(BarrierPort::new(&f.store, f.store.clone(), 2));
    let service = port.service();
    let mut ids = Vec::new();
    for name in ["left.pdf", "right.pdf"] {
        let (id, _) = prepare_and_put_upload(
            &f.pool,
            &f.store,
            &f.config,
            &f.ctx,
            f.owner,
            name,
            "application/pdf",
            body,
        )
        .await;
        ids.push(id);
    }
    let engine = Engine::new_or_panic_for_tests(
        SpiiceRegistry::new().freeze_or_panic_for_tests(),
        Arc::new(f.pg.clone()).storage_ports(),
    );
    let (left, right) = tokio::join!(
        engine.complete_upload_as_fact(&service, &f.ctx, f.owner, &ids[0], &[]),
        engine.complete_upload_as_fact(&service, &f.ctx, f.owner, &ids[1], &[]),
    );
    let (left, right) = (left.expect("left"), right.expect("right"));
    assert_eq!(left.fact.memory_id, right.fact.memory_id, "one Fact");
    assert_eq!(
        port.refreshes.load(Ordering::SeqCst),
        1,
        "the loser proposed again once"
    );

    let rows = receipts(&f.pool).await;
    assert_eq!(rows.len(), 2);
    let keeper = rows
        .iter()
        .find(|row| row.reused_here.is_none())
        .expect("keeper");
    let reused = rows
        .iter()
        .find(|row| row.reused_here == Some(true))
        .expect("reused");
    assert_eq!(reused.mounted_from_upload_id, Some(keeper.upload_id));
    assert_eq!(reused.object_key, keeper.object_key);
    assert_eq!(
        f.owed_keys().await,
        vec![format!("objects/{}", reused.upload_id)]
    );
    let drained = f.drain().await;
    assert_eq!((drained.purged, drained.failed), (1, 0));
    assert_eq!(versions_left(&f.config, &keeper.object_key).await, 1);
    assert_eq!(
        read_bytes(&f, &f.ctx, f.owner, &left.blob.cited_object_id).await,
        body
    );
    f.finish().await;
}

/// The cleanup after a reused completion's commit fails, and its reply is
/// lost. The object the completion gave up drains. The caller sends the
/// same completion again after the upload's lifetime: the same Fact and
/// cited file come back, the receipts stand, nothing is owed or charged a
/// second time, and the file reads.
#[tokio::test]
#[ignore = "needs the S3 lane: set PROXIIMA_S3_*"]
async fn a_lost_reply_to_a_reused_completion_replays_it() {
    let f = fixture_in_own_bucket().await;
    let body: &'static [u8] = b"answered twice";
    let service = service_of(&f.store);
    let (_, first) = upload_with(&f, &service, &f.ctx, f.owner, "first.pdf", body).await;
    let faulty = Arc::new(BarrierPort::new(&f.store, f.store.clone(), 1).failing_next_finish());
    let (second, sent) =
        upload_with(&f, &faulty.service(), &f.ctx, f.owner, "second.pdf", body).await;
    assert!(
        faulty.finish_failed(),
        "the cleanup after the commit failed"
    );
    assert_eq!(sent.fact.memory_id, first.fact.memory_id);
    let before = receipts(&f.pool).await;
    let holdings_before = holdings(&f, f.owner).await;
    assert_eq!(f.owed_keys().await, vec![format!("objects/{second}")]);
    let drained = f.drain().await;
    assert_eq!((drained.purged, drained.failed), (1, 0));
    sqlx::query(
        "UPDATE proxiima_core.blob_uploads SET expires_at = now() - interval '1 day'
          WHERE upload_id = $1",
    )
    .bind(second)
    .execute(&f.pool)
    .await
    .expect("past its lifetime");

    let again = Engine::new_or_panic_for_tests(
        SpiiceRegistry::new().freeze_or_panic_for_tests(),
        Arc::new(f.pg.clone()).storage_ports(),
    )
    .complete_upload_as_fact(&service, &f.ctx, f.owner, &second.to_string(), &[])
    .await
    .expect("the resent completion replays");
    assert_eq!(again.fact.memory_id, sent.fact.memory_id);
    assert_eq!(again.blob.cited_object_id, sent.blob.cited_object_id);
    assert_eq!(again.blob.filename, "second.pdf");
    assert!(again.blob.idempotent_replay);
    assert_eq!(
        receipts(&f.pool).await,
        before,
        "the replay rewrites no receipt"
    );
    assert!(f.owed_keys().await.is_empty(), "no second debt");
    assert_eq!(
        holdings(&f, f.owner).await,
        holdings_before,
        "no second charge"
    );
    assert_eq!(
        read_bytes(&f, &f.ctx, f.owner, &again.blob.cited_object_id).await,
        body
    );
    f.finish().await;
}

/// The earlier payload cannot be read: the second upload completes with
/// its own object as it would without reuse, owes nothing, and reads.
/// Reuse never costs a completion.
#[tokio::test]
#[ignore = "needs the S3 lane: set PROXIIMA_S3_*"]
async fn an_unreadable_payload_leaves_the_upload_its_own_object() {
    let f = fixture_in_own_bucket().await;
    let body: &'static [u8] = b"the keeper cannot be read";
    let (first, _) = upload_with(&f, &service_of(&f.store), &f.ctx, f.owner, "a.pdf", body).await;
    // Same store, refused credentials: every read of the payload fails
    // with something other than "not found".
    let port = Arc::new(BarrierPort::new(&f.store, f.refusing_store(), 1));
    let (second, completed) =
        upload_with(&f, &port.service(), &f.ctx, f.owner, "b.pdf", body).await;
    let rows = receipts(&f.pool).await;
    let own = rows
        .iter()
        .find(|row| row.upload_id == second)
        .expect("row");
    assert_eq!(own.mounted_from_upload_id, None);
    assert_eq!(own.reused_here, None);
    assert_eq!(own.object_key, format!("objects/{second}"));
    assert!(f.owed_keys().await.is_empty(), "nothing given up");
    assert_eq!(
        read_bytes(&f, &f.ctx, f.owner, &completed.blob.cited_object_id).await,
        body
    );
    assert_eq!(
        versions_left(&f.config, &format!("objects/{first}")).await,
        1
    );
    f.finish().await;
}

/// The earlier payload holds other bytes of the same length: the second
/// upload keeps its own object, and the file reads from it.
#[tokio::test]
#[ignore = "needs the S3 lane: set PROXIIMA_S3_*"]
async fn a_corrupt_payload_leaves_the_upload_its_own_object() {
    let f = fixture_in_own_bucket().await;
    let body: &'static [u8] = b"genuine bytes";
    let service = service_of(&f.store);
    let (first, _) = upload_with(&f, &service, &f.ctx, f.owner, "a.pdf", body).await;
    put_object_via_sdk(&f.config, &format!("objects/{first}"), b"corrupt bytes").await;
    let (second, completed) = upload_with(&f, &service, &f.ctx, f.owner, "b.pdf", body).await;
    let rows = receipts(&f.pool).await;
    let own = rows
        .iter()
        .find(|row| row.upload_id == second)
        .expect("row");
    assert_eq!((own.mounted_from_upload_id, own.reused_here), (None, None));
    assert!(f.owed_keys().await.is_empty());
    assert_eq!(
        read_bytes(&f, &f.ctx, f.owner, &completed.blob.cited_object_id).await,
        body,
        "the new upload repairs the file"
    );
    f.finish().await;
}

/// A second endpoint over the same database, with the same credentials and
/// bucket name: what a stale replica of the first looks like to a store.
fn second_endpoint(config: &S3RuntimeConfig) -> S3RuntimeConfig {
    let endpoint = std::env::var("PROXIIMA_TEST_S3_SECOND_ENDPOINT_URL").expect(
        "the S3 lane needs PROXIIMA_TEST_S3_SECOND_ENDPOINT_URL, a second S3 endpoint with the \
         same credentials (see docs/contributing.md)",
    );
    S3RuntimeConfig {
        endpoint_url: Some(endpoint),
        ..config.clone()
    }
}

/// The earlier payload is gone from the upload's endpoint and present at
/// another, as on a stale replica. A store configured for that other
/// endpoint refuses to finish the upload or to propose for it, before it
/// reads anything, so it can never verify bytes there and give up the
/// upload's own object here. The upload's own store completes it on its own
/// object, which reads after the drain.
#[tokio::test]
#[ignore = "needs the S3 lane: set PROXIIMA_S3_*"]
async fn a_store_at_another_endpoint_cannot_settle_an_upload() {
    let f = fixture_in_own_bucket().await;
    let body: &'static [u8] = b"one file, two endpoints";
    let (first, kept) = upload_with(
        &f,
        &service_of(&f.store),
        &f.ctx,
        f.owner,
        "first.pdf",
        body,
    )
    .await;
    let (staged, _) = prepare_and_put_upload(
        &f.pool,
        &f.store,
        &f.config,
        &f.ctx,
        f.owner,
        "next.pdf",
        "application/pdf",
        body,
    )
    .await;
    let proposal = CitedBlobPort::stage_upload(&f.store, &f.ctx, f.owner, &staged)
        .await
        .expect("stage")
        .reuse;
    assert!(proposal.mounted_key().is_some(), "{proposal:?}");

    let payload = format!("objects/{first}");
    f.config
        .client()
        .delete_object()
        .bucket(&f.config.bucket)
        .key(&payload)
        .send()
        .await
        .expect("the payload goes here");
    let mirror = second_endpoint(&f.config);
    mirror
        .client()
        .create_bucket()
        .bucket(&mirror.bucket)
        .send()
        .await
        .expect("the bucket at the other endpoint");
    put_object_via_sdk(&mirror, &payload, body).await;
    let elsewhere = CitedBlobStore::new(
        f.pg.clone_pool_for_backend(),
        mirror,
        f.pg.platform_scope_for_host(),
    )
    .expect("the other endpoint's store");
    assert_ne!(elsewhere.store_id(), f.store.store_id());

    let cited = Uuid::parse_str(&kept.blob.cited_object_id).expect("cited object id");
    let finish = elsewhere
        .finish_upload(&f.ctx, f.owner, &staged, cited)
        .await;
    assert!(
        matches!(&finish, Err(BlobError::State(message)) if message.contains("this store is")),
        "{finish:?}"
    );
    let refresh = CitedBlobPort::propose_reuse(&elsewhere, &f.ctx, f.owner, &staged).await;
    assert!(
        matches!(&refresh, Err(StorageError::ConstraintViolation(message)) if message.contains("this store is")),
        "{refresh:?}"
    );
    assert!(f.owed_keys().await.is_empty(), "nothing given up");

    f.store
        .finish_upload(&f.ctx, f.owner, &staged, cited)
        .await
        .expect("its own store finishes it");
    let drained = f.drain().await;
    assert_eq!((drained.failed, drained.remaining()), (0, 0));
    assert_eq!(
        versions_left(&f.config, &format!("objects/{staged}")).await,
        1,
        "the upload kept its own object"
    );
    assert_eq!(
        read_bytes(&f, &f.ctx, f.owner, &kept.blob.cited_object_id).await,
        body
    );
    f.finish().await;
}

/// A store configured for another bucket refuses to stage an upload before
/// it reads or publishes anything: the receipt stays as it was, though the
/// transfer copy is there for that store to read too.
#[tokio::test]
#[ignore = "needs the S3 lane: set PROXIIMA_S3_*"]
async fn a_store_for_another_bucket_stages_nothing() {
    let f = fixture_in_own_bucket().await;
    let body: &'static [u8] = b"staged by the wrong store";
    let (staged, transfer_key) = prepare_and_put_upload(
        &f.pool,
        &f.store,
        &f.config,
        &f.ctx,
        f.owner,
        "foreign.pdf",
        "application/pdf",
        body,
    )
    .await;
    let receipt = || async {
        sqlx::query_scalar::<_, serde_json::Value>(
            "SELECT to_jsonb(u) FROM proxiima_core.blob_uploads u WHERE upload_id = $1::uuid",
        )
        .bind(&staged)
        .fetch_one(&f.pool)
        .await
        .expect("receipt")
    };
    let before = receipt().await;
    let other = S3RuntimeConfig {
        bucket: format!("prx-other-{}", Uuid::now_v7().simple()),
        ..f.config.clone()
    };
    other
        .client()
        .create_bucket()
        .bucket(&other.bucket)
        .send()
        .await
        .expect("the other bucket");
    put_object_via_sdk(&other, &transfer_key, body).await;
    let elsewhere = CitedBlobStore::new(
        f.pg.clone_pool_for_backend(),
        other.clone(),
        f.pg.platform_scope_for_host(),
    )
    .expect("the other bucket's store");

    let refused = CitedBlobPort::stage_upload(&elsewhere, &f.ctx, f.owner, &staged).await;
    assert!(
        matches!(&refused, Err(StorageError::ConstraintViolation(message)) if message.contains("this store is")),
        "{refused:?}"
    );
    assert_eq!(receipt().await, before, "the receipt is as it was");
    assert_eq!(
        versions_left(&f.config, &format!("objects/{staged}")).await,
        0,
        "nothing published in the receipt's bucket"
    );
    assert_eq!(
        versions_left(&other, &format!("objects/{staged}")).await,
        0,
        "nothing published there"
    );
    f.finish().await;
}

/// Five uploads of one file complete at once, and no earlier payload can be
/// read. Each round one of them keeps its own object and the others find
/// it stale and propose again, until the last runs out of refreshes: it
/// keeps its own object too (`Proxiima.Citations.keeping_the_own_object_never_refreshes`).
/// All five complete on their own objects, and the file reads.
#[tokio::test]
#[ignore = "needs the S3 lane: set PROXIIMA_S3_*"]
async fn uploads_that_cannot_read_each_other_all_complete() {
    let f = fixture_in_own_bucket().await;
    let body: &'static [u8] = b"five at once, none readable";
    let port =
        Arc::new(BarrierPort::new(&f.store, f.refusing_store(), 5).in_refresh_rounds(&[4, 3, 2]));
    let service = port.service();
    let mut ids = Vec::new();
    for _ in 0..5 {
        let (id, _) = prepare_and_put_upload(
            &f.pool,
            &f.store,
            &f.config,
            &f.ctx,
            f.owner,
            "same.pdf",
            "application/pdf",
            body,
        )
        .await;
        ids.push(id);
    }
    let engine = Engine::new_or_panic_for_tests(
        SpiiceRegistry::new().freeze_or_panic_for_tests(),
        Arc::new(f.pg.clone()).storage_ports(),
    );
    let complete =
        |index: usize| engine.complete_upload_as_fact(&service, &f.ctx, f.owner, &ids[index], &[]);
    let outcomes = tokio::join!(
        complete(0),
        complete(1),
        complete(2),
        complete(3),
        complete(4)
    );
    let completed: Vec<_> = [outcomes.0, outcomes.1, outcomes.2, outcomes.3, outcomes.4]
        .into_iter()
        .map(|outcome| outcome.expect("every upload completes"))
        .collect();
    assert_eq!(
        port.refreshes.load(Ordering::SeqCst),
        9,
        "four, three and two refreshes; the last upload then kept its own object"
    );
    let rows = receipts(&f.pool).await;
    assert_eq!(rows.len(), 5);
    for row in &rows {
        assert_eq!(
            (
                row.mounted_from_upload_id,
                row.reused_here,
                row.object_key.clone()
            ),
            (None, None, format!("objects/{}", row.upload_id)),
        );
        assert_eq!(versions_left(&f.config, &row.object_key).await, 1);
    }
    assert!(f.owed_keys().await.is_empty(), "nothing given up");
    assert_eq!(
        read_bytes(&f, &f.ctx, f.owner, &completed[0].blob.cited_object_id).await,
        body
    );
    f.finish().await;
}

/// A store that does not reuse: its stage proposes to keep the upload's own
/// object, and it leaves `propose_reuse` as the port declares it.
struct OwnObjectsPort(CitedBlobStore);

#[async_trait::async_trait]
impl CitedBlobPort for OwnObjectsPort {
    async fn prepare_upload(
        &self,
        authz: &AuthzContext,
        owner: OwnerId,
        filename: &str,
        mime: &str,
        byte_len: u64,
    ) -> Result<CitedBlobUploadPrepared, StorageError> {
        CitedBlobPort::prepare_upload(&self.0, authz, owner, filename, mime, byte_len).await
    }

    async fn stage_upload(
        &self,
        authz: &AuthzContext,
        owner: OwnerId,
        upload_id: &str,
    ) -> Result<CitedBlobStaged, StorageError> {
        let mut staged = CitedBlobPort::stage_upload(&self.0, authz, owner, upload_id).await?;
        staged.reuse = proxiima_core::storage_ports::ReuseProposal::KeepOwn;
        Ok(staged)
    }

    async fn finish_upload(
        &self,
        authz: &AuthzContext,
        owner: OwnerId,
        upload_id: &str,
        cited_object_id: Uuid,
    ) -> Result<(), StorageError> {
        CitedBlobPort::finish_upload(&self.0, authz, owner, upload_id, cited_object_id).await
    }

    async fn abort_upload(
        &self,
        authz: &AuthzContext,
        owner: OwnerId,
        upload_id: &str,
    ) -> Result<CitedBlobUploadAborted, StorageError> {
        CitedBlobPort::abort_upload(&self.0, authz, owner, upload_id).await
    }

    async fn find_held_blobs(
        &self,
        authz: &AuthzContext,
        owner: OwnerId,
        content_hashes: &[[u8; 32]],
    ) -> Result<Vec<CitedBlobHeld>, StorageError> {
        CitedBlobPort::find_held_blobs(&self.0, authz, owner, content_hashes).await
    }
}

/// The upgrade path for a store that does not reuse: a second identical
/// upload completes on its own object beside the first, as before reuse.
#[tokio::test]
#[ignore = "needs the S3 lane: set PROXIIMA_S3_*"]
async fn a_store_that_does_not_reuse_keeps_a_repeat_on_its_own_object() {
    let f = fixture_in_own_bucket().await;
    let body: &'static [u8] = b"no reuse here";
    let service = CitedBlobService::new(Arc::new(OwnObjectsPort(f.store.clone())));
    let (_, first) = upload_with(&f, &service, &f.ctx, f.owner, "first.pdf", body).await;
    let (_, second) = upload_with(&f, &service, &f.ctx, f.owner, "second.pdf", body).await;
    assert_eq!(
        second.fact.memory_id, first.fact.memory_id,
        "one upload Fact"
    );
    let rows = receipts(&f.pool).await;
    assert_eq!(rows.len(), 2);
    for row in &rows {
        assert_eq!(
            (
                row.mounted_from_upload_id,
                row.reused_here,
                row.object_key.clone()
            ),
            (None, None, format!("objects/{}", row.upload_id)),
        );
        assert_eq!(versions_left(&f.config, &row.object_key).await, 1);
    }
    assert!(f.owed_keys().await.is_empty());
    assert_eq!(
        read_bytes(&f, &f.ctx, f.owner, &second.blob.cited_object_id).await,
        body
    );
    f.finish().await;
}

/// An earlier receipt of the file that records no SHA-256 has no evidence
/// to compare: a repeat neither mounts it nor is refused, and completes on
/// its own object.
#[tokio::test]
#[ignore = "needs the S3 lane: set PROXIIMA_S3_*"]
async fn a_receipt_without_a_sha256_leaves_a_repeat_its_own_object() {
    let f = fixture_in_own_bucket().await;
    let body: &'static [u8] = b"evidence missing";
    let service = service_of(&f.store);
    let (legacy, _) = upload_with(&f, &service, &f.ctx, f.owner, "first.pdf", body).await;
    sqlx::query("UPDATE proxiima_core.blob_uploads SET sha256 = NULL WHERE upload_id = $1")
        .bind(legacy)
        .execute(&f.pool)
        .await
        .expect("no digest evidence");
    let (repeat, completed) = upload_with(&f, &service, &f.ctx, f.owner, "repeat.pdf", body).await;
    let row = receipts(&f.pool)
        .await
        .into_iter()
        .find(|row| row.upload_id == repeat)
        .expect("row");
    assert_eq!(
        (row.mounted_from_upload_id, row.reused_here, row.object_key),
        (None, None, format!("objects/{repeat}"))
    );
    assert!(f.owed_keys().await.is_empty());
    assert_eq!(
        read_bytes(&f, &f.ctx, f.owner, &completed.blob.cited_object_id).await,
        body
    );
    f.finish().await;
}

/// A stage that read the transfer copy is held before it publishes. In
/// between, the same upload completes on the earlier payload and the object
/// it gave up drains. The held stage then publishes late: it finds the
/// upload completed and reused, owes both of the upload's own keys again,
/// and the next drain removes what it published. The payload still reads.
#[tokio::test]
#[ignore = "needs the S3 lane: set PROXIIMA_S3_*"]
async fn a_late_publication_after_a_reused_completion_is_owed() {
    let f = fixture_in_own_bucket().await;
    let body: &'static [u8] = b"published late";
    let service = service_of(&f.store);
    let (first, kept) = upload_with(&f, &service, &f.ctx, f.owner, "first.pdf", body).await;
    let (late, _) = prepare_and_put_upload(
        &f.pool,
        &f.store,
        &f.config,
        &f.ctx,
        f.owner,
        "late.pdf",
        "application/pdf",
        body,
    )
    .await;
    let engine = Engine::new_or_panic_for_tests(
        SpiiceRegistry::new().freeze_or_panic_for_tests(),
        Arc::new(f.pg.clone()).storage_ports(),
    );
    let own = format!("objects/{late}");
    let pause = f.store.pause_next_publication_for_tests();
    let held = CitedBlobPort::stage_upload(&f.store, &f.ctx, f.owner, &late);
    let meanwhile = async {
        pause.reached().await;
        engine
            .complete_upload_as_fact(&service, &f.ctx, f.owner, &late, &[])
            .await
            .expect("the upload completes on the earlier payload");
        assert_eq!(f.drain().await.purged, 1);
        assert_eq!(versions_left(&f.config, &own).await, 0);
        pause.resume();
    };
    let (held, ()) = tokio::join!(held, meanwhile);
    assert!(
        held.expect("the late stage answers")
            .already_completed
            .is_some(),
        "the late stage finds the upload completed"
    );
    assert_eq!(
        f.owed_keys().await,
        vec![own.clone(), format!("pending/{late}")]
    );
    assert_eq!(versions_left(&f.config, &own).await, 1, "published late");
    assert_eq!(f.drain().await.failed, 0);
    assert_eq!(versions_left(&f.config, &own).await, 0);
    assert_eq!(
        versions_left(&f.config, &format!("objects/{first}")).await,
        1
    );
    assert_eq!(
        read_bytes(&f, &f.ctx, f.owner, &kept.blob.cited_object_id).await,
        body
    );
    f.finish().await;
}
