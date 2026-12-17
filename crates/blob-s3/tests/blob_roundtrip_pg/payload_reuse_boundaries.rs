//! A payload two receipts share, at the edges of its life: the last
//! reference to the cited file, every erase scope, a forget and restore,
//! and a transfer. Each shared key is owed once, when no live receipt
//! claims it any more (`Proxiima.ObjectMaintenance.owesAtEnd`).

use super::implied_keys::{Fixture, fixture_in_own_bucket, versions_left};
use super::payload_reuse::{BarrierPort, read_bytes, service_of, upload_with};
use super::*;

use proxiima_core::lexical_language::LEXICAL_LANGUAGE_DEPLOYMENT_DEFAULT;
use proxiima_core::memory::payloads::AgentNoteV1;
use proxiima_core::owner_inverse::{EraseAuthorization, OwnerEraseOutcome, OwnerEraseTarget};
use proxiima_core::{FactWriteCommand, MemoryId, SidecarPayload};

/// One file uploaded twice by one owner: one upload Fact, the second
/// receipt reusing the first's payload, its given-up object drained.
struct Shared {
    first: Uuid,
    second: Uuid,
    fact: MemoryId,
    cited: String,
}

impl Shared {
    /// The one object both receipts read.
    fn payload(&self) -> String {
        format!("objects/{}", self.first)
    }

    /// Every key the two receipts owe when they end, sorted.
    fn owed_at_end(&self) -> Vec<String> {
        let mut keys = vec![
            format!("objects/{}", self.first),
            format!("objects/{}", self.second),
            format!("pending/{}", self.first),
            format!("pending/{}", self.second),
        ];
        keys.sort();
        keys
    }
}

async fn upload_twice(f: &Fixture, body: &'static [u8]) -> Shared {
    let service = service_of(&f.store);
    let (first, a) = upload_with(f, &service, &f.ctx, f.owner, "first.pdf", body).await;
    let (second, b) = upload_with(f, &service, &f.ctx, f.owner, "second.pdf", body).await;
    assert_eq!(b.fact.memory_id, a.fact.memory_id, "one upload Fact");
    let mounted: Option<Uuid> = sqlx::query_scalar(
        "SELECT mounted_from_upload_id FROM proxiima_core.blob_uploads
          WHERE upload_id = $1 AND reused_here",
    )
    .bind(second)
    .fetch_one(&f.pool)
    .await
    .expect("the second receipt reuses");
    assert_eq!(mounted, Some(first));
    let drained = f.drain().await;
    assert_eq!(
        (drained.purged, drained.failed, drained.remaining()),
        (1, 0, 0),
        "the given-up object drains"
    );
    Shared {
        first,
        second,
        fact: a.fact.memory_id,
        cited: a.blob.cited_object_id,
    }
}

fn engine_of(f: &Fixture) -> Engine {
    Engine::new_or_panic_for_tests(
        SpiiceRegistry::new().freeze_or_panic_for_tests(),
        Arc::new(f.pg.clone()).storage_ports(),
    )
}

/// The upload Fact is the only memory citing the file. A source erase
/// selects by the Fact's source, which an upload completion leaves unset,
/// and Memory is append-only, so the fixture sets one with triggers
/// suspended for this transaction alone.
async fn attribute_to_source(f: &Fixture, memory: MemoryId, source: &str) {
    let mut attribute = f.pool.begin().await.expect("begin attribution");
    sqlx::query("SET LOCAL session_replication_role = replica")
        .execute(&mut *attribute)
        .await
        .expect("suspend triggers");
    sqlx::query(
        "UPDATE proxiima_core.memory SET source_id = $2, ingest_key = 'reuse-key' WHERE t = $1",
    )
    .bind(memory.into_inner())
    .bind(source)
    .execute(&mut *attribute)
    .await
    .expect("attribute the Fact to a source");
    attribute.commit().await.expect("commit attribution");
}

/// Erase the person's content and keep the person, with the post-commit
/// purge refused so the debts stay to be read.
async fn erase_content_deferred(f: &Fixture) {
    tokio::time::sleep(Duration::from_millis(5)).await;
    let cutoff = time::OffsetDateTime::now_utc();
    let owner_moves = f.pg.owner_moves().await.expect("owner moves");
    let auth = EraseAuthorization::new_for_tests(OwnerEraseTarget::PersonalOwnerContent {
        user_id: f.user,
        cutoff,
        owner_moves,
    });
    let outcome = OwnerInversePort::erase_personal_owner_content(
        &f.deferred(),
        &auth,
        f.user,
        &transfer_surfaces(),
    )
    .await
    .expect("content erase");
    assert!(
        matches!(
            outcome,
            OwnerEraseOutcome::Completed {
                cold_object_purge_pending: true,
                ..
            }
        ),
        "{outcome:?}"
    );
}

/// Removing one reference to the shared file leaves it readable; a forget
/// and a restore of the other owe nothing; erasing the last reference owes
/// the payload, and each receipt's own keys, exactly once.
#[tokio::test]
#[ignore = "needs the S3 lane: set PROXIIMA_S3_*"]
async fn the_last_reference_owes_the_shared_payload_once() {
    let f = fixture_in_own_bucket().await;
    let body: &'static [u8] = b"uploaded twice, cited twice";
    let shared = upload_twice(&f, body).await;
    let engine = engine_of(&f);
    let note = AgentNoteV1 {
        note_id: Uuid::now_v7(),
        title: "cites the file".into(),
        body: "by reference".into(),
        tags: Vec::new(),
        idempotency_key: None,
    };
    let mut draft = FactWriteCommand::from_payload("test/payload-reuse", &note);
    draft.lexical_language = Some(LEXICAL_LANGUAGE_DEPLOYMENT_DEFAULT.to_owned());
    let authorized = engine
        .authorize_fact_with_citation_by_ref(
            &f.ctx,
            draft,
            Uuid::parse_str(&shared.cited).expect("cited object id"),
            &[SidecarPayload::fact(note.clone())],
        )
        .await
        .expect("authorize the citing Fact");
    let citing = engine
        .ingest_authorized_fact(&authorized)
        .await
        .expect("citing Fact")
        .memory_id;

    assert_eq!(
        f.erase_series_owing(shared.fact).await,
        Vec::<String>::new(),
        "the file is still cited"
    );
    assert!(f.owed_keys().await.is_empty());
    assert_eq!(read_bytes(&f, &f.ctx, f.owner, &shared.cited).await, body);

    engine
        .forget_memory(&f.ctx, f.owner, citing)
        .await
        .expect("forget");
    assert!(
        f.owed_keys().await.is_empty(),
        "a forgotten Fact comes back"
    );
    assert!(
        engine
            .restore_memory(&f.ctx, f.owner, citing)
            .await
            .expect("restore")
    );
    assert_eq!(read_bytes(&f, &f.ctx, f.owner, &shared.cited).await, body);

    assert_eq!(f.erase_series_owing(citing).await, shared.owed_at_end());
    assert_eq!(f.owed_keys().await, shared.owed_at_end());
    let drained = f.drain().await;
    assert_eq!((drained.failed, drained.remaining()), (0, 0));
    assert_eq!(versions_left(&f.config, &shared.payload()).await, 0);
    f.finish().await;
}

#[derive(Clone, Copy, Debug)]
enum Scope {
    Series,
    Source,
    PersonContent,
    Owner,
}

/// Every erase scope that reaches the shared file owes the payload once and
/// each receipt's own keys. A third upload of the same file, staged and
/// cited by no memory, is not content: a content erase leaves it, and it
/// then completes with its own object, which reads.
async fn an_erase_owes_the_shared_payload_once(scope: Scope) {
    let f = fixture_in_own_bucket().await;
    let body: &'static [u8] = b"erased in every scope";
    let shared = upload_twice(&f, body).await;
    attribute_to_source(&f, shared.fact, "reuse-src").await;
    let (staged, _) = prepare_and_put_upload(
        &f.pool,
        &f.store,
        &f.config,
        &f.ctx,
        f.owner,
        "staged.pdf",
        "application/pdf",
        body,
    )
    .await;

    match scope {
        Scope::Series => {
            f.erase_series_owing(shared.fact).await;
        }
        Scope::Source => f.erase_source_deferred("reuse-src").await,
        Scope::PersonContent => erase_content_deferred(&f).await,
        Scope::Owner => f.erase_owner_deferred().await,
    }
    let owed = f.owed_keys().await;
    if let Scope::Owner = scope {
        // The staged upload goes with its owner.
        for key in shared.owed_at_end() {
            assert!(owed.contains(&key), "{key} in {owed:?}");
        }
        assert!(owed.contains(&format!("pending/{staged}")), "{owed:?}");
        assert!(
            owed.iter().all(|key| key.ends_with(&staged)
                || key.ends_with(&shared.first.to_string())
                || key.ends_with(&shared.second.to_string())),
            "{owed:?}"
        );
    } else {
        assert_eq!(owed, shared.owed_at_end(), "{scope:?}");
    }
    let drained = f.drain().await;
    assert_eq!((drained.failed, drained.remaining()), (0, 0), "{scope:?}");
    assert_eq!(
        versions_left(&f.config, &shared.payload()).await,
        0,
        "{scope:?}"
    );

    if !matches!(scope, Scope::Owner) {
        let completed = engine_of(&f)
            .complete_upload_as_fact(&service_of(&f.store), &f.ctx, f.owner, &staged, &[])
            .await
            .expect("the staged upload completes");
        let (key, mounted): (String, Option<Uuid>) = sqlx::query_as(
            "SELECT object_key, mounted_from_upload_id FROM proxiima_core.blob_uploads
              WHERE upload_id = $1::uuid",
        )
        .bind(&staged)
        .fetch_one(&f.pool)
        .await
        .expect("staged receipt");
        assert_eq!(
            (key, mounted),
            (format!("objects/{staged}"), None),
            "{scope:?}: nothing left to reuse"
        );
        assert_eq!(
            read_bytes(&f, &f.ctx, f.owner, &completed.blob.cited_object_id).await,
            body,
            "{scope:?}"
        );
    }
    f.finish().await;
}

#[tokio::test]
#[ignore = "needs the S3 lane: set PROXIIMA_S3_*"]
async fn a_series_erase_owes_the_shared_payload_once() {
    an_erase_owes_the_shared_payload_once(Scope::Series).await;
}

#[tokio::test]
#[ignore = "needs the S3 lane: set PROXIIMA_S3_*"]
async fn a_source_erase_owes_the_shared_payload_once() {
    an_erase_owes_the_shared_payload_once(Scope::Source).await;
}

#[tokio::test]
#[ignore = "needs the S3 lane: set PROXIIMA_S3_*"]
async fn a_content_erase_owes_the_shared_payload_once() {
    an_erase_owes_the_shared_payload_once(Scope::PersonContent).await;
}

#[tokio::test]
#[ignore = "needs the S3 lane: set PROXIIMA_S3_*"]
async fn an_owner_erase_owes_the_shared_payload_once() {
    an_erase_owes_the_shared_payload_once(Scope::Owner).await;
}

/// A transfer moves both receipts in place: the destination reads the
/// shared payload, the source's erase leaves it, and the destination's
/// erase removes it.
#[tokio::test]
#[ignore = "needs the S3 lane: set PROXIIMA_S3_*"]
async fn a_transfer_moves_a_shared_payload_in_place() {
    let f = fixture_in_own_bucket().await;
    let body: &'static [u8] = b"moved with both receipts";
    let shared = upload_twice(&f, body).await;
    let (destination, dest_ctx) = group_destination();
    transfer_via_engine(
        &f.pg,
        &f.db_name,
        f.user,
        EntityId::Memory(shared.fact),
        destination,
    )
    .await
    .expect("transfer");

    let moved: Vec<(Uuid, String, Option<Uuid>, Option<bool>)> = sqlx::query_as(
        "SELECT upload_id, object_key, mounted_from_upload_id, reused_here
           FROM proxiima_core.blob_uploads WHERE owner_id = $1 ORDER BY upload_id",
    )
    .bind(destination.into_inner())
    .fetch_all(&f.pool)
    .await
    .expect("moved receipts");
    assert_eq!(
        moved,
        vec![
            (shared.first, shared.payload(), None, None),
            (
                shared.second,
                shared.payload(),
                Some(shared.first),
                Some(true)
            ),
        ]
    );
    assert_eq!(
        read_bytes(&f, &dest_ctx, destination, &shared.cited).await,
        body
    );

    erase_owner_and_drain(&f.pg, &f.store, f.owner).await;
    assert_eq!(
        versions_left(&f.config, &shared.payload()).await,
        1,
        "the source's erase leaves what it moved away"
    );
    assert_eq!(
        read_bytes(&f, &dest_ctx, destination, &shared.cited).await,
        body
    );

    erase_owner_and_drain(&f.pg, &f.store, destination).await;
    assert_eq!(versions_left(&f.config, &shared.payload()).await, 0);
    f.finish().await;
}

/// A repeat stages and is held with a proposal to mount the earlier
/// payload. Meanwhile the person's content is erased and drained, so the
/// payload is gone. The completion finds its proposal stale, proposes again
/// once, keeps its own object, and reads.
#[tokio::test]
#[ignore = "needs the S3 lane: set PROXIIMA_S3_*"]
async fn a_content_erase_while_a_repeat_is_held_keeps_the_repeat_whole() {
    let f = fixture_in_own_bucket().await;
    let body: &'static [u8] = b"erased under a held proposal";
    let shared = upload_twice(&f, body).await;
    let (staged, _) = prepare_and_put_upload(
        &f.pool,
        &f.store,
        &f.config,
        &f.ctx,
        f.owner,
        "held.pdf",
        "application/pdf",
        body,
    )
    .await;
    let port = Arc::new(BarrierPort::new(&f.store, f.store.clone(), 2).holding());
    let service = port.service();
    let engine = engine_of(&f);
    let completion = engine.complete_upload_as_fact(&service, &f.ctx, f.owner, &staged, &[]);
    let erase = async {
        port.meet().await;
        let held = CitedBlobPort::propose_reuse(&f.store, &f.ctx, f.owner, &staged)
            .await
            .expect("a proposal");
        assert_eq!(
            held.mounted_key(),
            Some(shared.payload()),
            "held on a mount"
        );
        erase_content_deferred(&f).await;
        let drained = f.drain().await;
        assert_eq!((drained.failed, drained.remaining()), (0, 0));
        assert_eq!(versions_left(&f.config, &shared.payload()).await, 0);
        port.meet().await;
    };
    let (completed, ()) = tokio::join!(completion, erase);
    let completed = completed.expect("the repeat completes");
    assert_eq!(port.refreshes.load(std::sync::atomic::Ordering::SeqCst), 1);
    let (key, mounted): (String, Option<Uuid>) = sqlx::query_as(
        "SELECT object_key, mounted_from_upload_id FROM proxiima_core.blob_uploads
          WHERE upload_id = $1::uuid",
    )
    .bind(&staged)
    .fetch_one(&f.pool)
    .await
    .expect("the repeat's receipt");
    assert_eq!((key.clone(), mounted), (format!("objects/{staged}"), None));
    assert_eq!(
        versions_left(&f.config, &key).await,
        1,
        "its own object stays"
    );
    assert_eq!(
        read_bytes(&f, &f.ctx, f.owner, &completed.blob.cited_object_id).await,
        body
    );
    f.finish().await;
}
