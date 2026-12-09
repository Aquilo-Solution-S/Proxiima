//! An owner's archive with a cited file, exported from one store and
//! imported into another: the file reads back from the destination's object
//! store, and an archive whose file is altered, absent, too large, placed by
//! another boot's store, owed for purge or gone by the commit publishes
//! nothing.

use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::sync::Arc;

use proxiima_core::authz::SystemAuthorityBinding;
use proxiima_core::owner_inverse::{ExportAuthorization, OwnerExportStream, OwnerExportTarget};
use proxiima_core::storage_ports::{CitedBlobReadError, CitedBlobReadPort, OwnerInversePort};
use proxiima_core::test_fixtures::authenticated_context;
use proxiima_core::verbs::goal_write::{
    GoalAuthorship, GoalCreateRequest, GoalTopologyWrite, IdempotencyKey,
};
use proxiima_core::{
    ArchiveEntry, ArchiveFiles, ArchiveImportError, AuthPath, AuthzContext, Engine, GoalHandle,
    GoalPublicationInput, MemoryId, NotCarriedReason, OwnerId, OwnerImportError,
    OwnerImportRefusal, PublicationUse, SimpleTextGoalV1, SpiiceRegistry, UPLOADED_BLOB_SCHEMA_ID,
    UserId,
};
use proxiima_pg_testkit::DbGuard;
use proxiima_storage_pg::PgStorage;
use proxiima_storage_pg::test_fixtures::{TestNote, create_user, fresh_pg};
use uuid::Uuid;

use super::tests::{FILE, FakeS3, ObjectsHandle, receipt};
use super::*;

const UPLOADS: &str = "proxiima_core.blob_uploads";

/// An archive's files, by blob, the ones it declares not carried, and how
/// many reads it answered.
struct Files {
    by_blob: BTreeMap<Uuid, Vec<u8>>,
    not_carried: BTreeMap<Uuid, NotCarriedReason>,
    reads: usize,
}

impl Files {
    fn of(source: &Source, bytes: &[u8]) -> Self {
        Self::new(BTreeMap::from([(source.blob_id, bytes.to_vec())]))
    }

    /// An archive that carries no file and declares `source`'s not carried.
    fn declaring(source: &Source, reason: &NotCarriedReason) -> Self {
        let mut files = Self::new(BTreeMap::new());
        files.not_carried.insert(source.blob_id, reason.clone());
        files
    }

    const fn new(by_blob: BTreeMap<Uuid, Vec<u8>>) -> Self {
        Self {
            by_blob,
            not_carried: BTreeMap::new(),
            reads: 0,
        }
    }
}

impl ArchiveFiles for Files {
    fn entry(&self, blob_id: Uuid) -> ArchiveEntry {
        if self.by_blob.contains_key(&blob_id) {
            ArchiveEntry::Carried
        } else {
            self.not_carried
                .get(&blob_id)
                .cloned()
                .map_or(ArchiveEntry::Absent, ArchiveEntry::NotCarried)
        }
    }

    fn read(
        &mut self,
        blob_id: Uuid,
        max_bytes: u64,
    ) -> impl Future<Output = std::io::Result<Vec<u8>>> + Send {
        self.reads += 1;
        let mut bytes = self.by_blob[&blob_id].clone();
        bytes.truncate(usize::try_from(max_bytes).unwrap_or(usize::MAX));
        std::future::ready(Ok(bytes))
    }
}

/// A person whose Fact cites an uploaded file, exported from a first store.
/// The file has two completed receipts, the second mounted from the first,
/// and an aborted upload sits beside them.
struct Source {
    owner: OwnerId,
    blob_id: Uuid,
    minting: Uuid,
    stream: Vec<u8>,
    _db: DbGuard,
}

impl Source {
    async fn export() -> Self {
        let (pg, db) = fresh_pg("archive_import_source").await;
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        create_user(pg.pool_for_tests(), user)
            .await
            .expect("person");
        let digests = receipt(FILE);
        // Raw rows: the source's upload lane needs an object store, and the
        // archive carries the bytes itself.
        let blob_id: Uuid = sqlx::query_scalar(
            "INSERT INTO proxiima_core.blob (schema_id, owner_id, content_hash)
             VALUES ($1, $2, $3) RETURNING blob_id",
        )
        .bind(UPLOADED_BLOB_SCHEMA_ID)
        .bind(owner.into_inner())
        .bind(digests.content_hash.to_vec())
        .fetch_one(pg.pool_for_tests())
        .await
        .expect("blob");
        let minting = Uuid::now_v7();
        for (upload_id, mounted_from, status) in [
            (minting, None, "completed"),
            (Uuid::now_v7(), Some(minting), "completed"),
            (Uuid::now_v7(), None, "aborted"),
        ] {
            let completed = status == "completed";
            sqlx::query(
                "INSERT INTO proxiima_core.blob_uploads
                    (upload_id, owner_id, bucket, object_key, filename, mime,
                     expected_byte_len, status, blob_id, sha256, content_hash,
                     expires_at, completed_at, aborted_at, mounted_from_upload_id,
                     object_store)
                 VALUES ($1, $2, 'source-bucket', 'objects/' || coalesce($9, $1)::text,
                         'oven.pdf', 'application/pdf', $3, $4::proxiima_core.blob_upload_status,
                         $5, $6, $7, now() + interval '1 hour',
                         CASE WHEN $8 THEN now() END, CASE WHEN NOT $8 THEN now() END,
                         $9, 'source:store')",
            )
            .bind(upload_id)
            .bind(owner.into_inner())
            .bind(i64::try_from(digests.byte_len).expect("length"))
            .bind(status)
            .bind(completed.then_some(blob_id))
            .bind(completed.then(|| digests.sha256.to_vec()))
            .bind(completed.then(|| digests.content_hash.to_vec()))
            .bind(completed)
            .bind(mounted_from)
            .execute(pg.pool_for_tests())
            .await
            .expect("upload receipt");
        }
        TestNote::new("oven plan", "the plan is in the file")
            .blob(blob_id)
            .create(&pg, owner)
            .await
            .expect("a Fact cites the file");
        let mut stream = Vec::new();
        pg.export_owner(
            &ExportAuthorization::new_for_tests(OwnerExportTarget::PersonalOwner { user_id: user }),
            pg.surfaces(),
            &mut stream,
        )
        .await
        .expect("export");
        Self {
            owner,
            blob_id,
            minting,
            stream,
            _db: db,
        }
    }

    fn key(&self) -> String {
        format!("objects/{}", self.minting)
    }
}

/// How a destination's engine is wired to its object store.
#[derive(Default)]
struct Wiring {
    /// The most bytes one object may hold, when not the default.
    max_blob_bytes: Option<u64>,
    /// Whether the object store answers to another engine's boot.
    stranger: bool,
    /// What befalls each placed object before the import commits.
    meanwhile: Option<Meanwhile>,
}

/// A second store, its engine and the object store its boot wired in.
struct Destination {
    pg: PgStorage,
    engine: Engine,
    s3: FakeS3,
    store: CitedBlobStore,
    _db: DbGuard,
}

impl Destination {
    async fn new() -> Self {
        Self::wired(Wiring::default()).await
    }

    async fn wired(wiring: Wiring) -> Self {
        let (pg, db) = fresh_pg("archive_import_destination").await;
        let s3 = FakeS3::start().await;
        let store = s3.store_over(&pg, wiring.max_blob_bytes);
        let objects: Arc<dyn ImportObjectStore> = match wiring.meanwhile {
            None => Arc::new(store.clone()),
            Some(meanwhile) => Arc::new(Racing {
                store: store.clone(),
                pg: pg.clone(),
                objects: s3.handle(),
                meanwhile,
            }),
        };
        let new_engine = |pg: &PgStorage| {
            Engine::new_or_panic_for_tests(
                SpiiceRegistry::new().freeze_or_panic_for_tests(),
                Arc::new(pg.clone()).storage_ports(),
            )
        };
        let (engine, authority) = new_engine(&pg)
            .with_import_object_store(objects)
            .into_system_authority();
        let (_, stranger) = new_engine(&pg).into_system_authority();
        store
            .bind_system_authority(if wiring.stranger {
                &stranger
            } else {
                &authority
            })
            .expect("bind");
        Self {
            pg,
            engine,
            s3,
            store,
            _db: db,
        }
    }

    async fn import(
        &self,
        source: &Source,
        files: &mut Files,
    ) -> Result<proxiima_core::OwnerImportReceipt, ArchiveImportError> {
        let operator = AuthzContext::for_subject(UserId::new(Uuid::now_v7()), AuthPath::System);
        let stream = OwnerExportStream::parse(&source.stream).expect("a stream");
        self.engine
            .import_owner_archive(&operator, stream, files)
            .await
    }

    /// Queue a purge of `key` in this store's object store.
    async fn owe(&self, key: &str) {
        owe(&self.pg, &self.store, key).await;
    }

    /// `source`'s file is uploaded again. Its receipt completed before the
    /// imported ones, so only the disposition puts it first.
    async fn upload_again(&self, source: &Source) -> Uuid {
        let upload_id = Uuid::now_v7();
        let key = format!("objects/{upload_id}");
        // Raw INSERT: the upload lane needs a presigned transfer the test
        // server does not answer; the receipt it completes is this row.
        sqlx::query(
            "INSERT INTO proxiima_core.blob_uploads
                (upload_id, owner_id, bucket, object_store, object_key, filename, mime,
                 expected_byte_len, status, blob_id, sha256, content_hash, expires_at,
                 completed_at)
             SELECT $1, owner_id, bucket, object_store, $2, filename, mime,
                    expected_byte_len, status, blob_id, sha256, content_hash, expires_at,
                    completed_at - interval '1 day'
               FROM proxiima_core.blob_uploads
              WHERE blob_id = $3
              LIMIT 1",
        )
        .bind(upload_id)
        .bind(&key)
        .bind(source.blob_id)
        .execute(self.pg.pool_for_tests())
        .await
        .expect("a receipt of the upload");
        self.s3.handle().put(&key, FILE);
        upload_id
    }

    /// The object keys this store's upload receipts name.
    async fn receipt_keys(&self) -> Vec<String> {
        sqlx::query_scalar("SELECT object_key FROM proxiima_core.blob_uploads ORDER BY 1")
            .fetch_all(self.pg.pool_for_tests())
            .await
            .expect("receipts")
    }

    async fn memories(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM proxiima_core.memory")
            .fetch_one(self.pg.pool_for_tests())
            .await
            .expect("memories")
    }

    /// Nothing was published, and nothing was removed from the object store.
    async fn published_nothing(&self) {
        assert!(self.receipt_keys().await.is_empty());
        assert_eq!(self.memories().await, 0);
        assert!(self.s3.only_put_get_and_head(), "{:?}", self.s3.requests());
    }
}

/// Queue a purge of `key` in `store`.
async fn owe(pg: &PgStorage, store: &CitedBlobStore, key: &str) {
    sqlx::query(
        "INSERT INTO proxiima_core.cold_purge_pending (object_key, owner_id, object_store)
         VALUES ($1, NULL, $2)",
    )
    .bind(key)
    .bind(store.store_id().as_str())
    .execute(pg.pool_for_tests())
    .await
    .expect("a purge debt");
}

fn refused(error: &ArchiveImportError) -> Option<&OwnerImportRefusal> {
    match error {
        ArchiveImportError::Import(OwnerImportError::Refused(refusal)) => Some(refusal),
        _ => None,
    }
}

#[tokio::test]
async fn an_archived_file_reads_back_from_the_destination_store() {
    let source = Source::export().await;
    let destination = Destination::new().await;
    let imported = destination
        .import(&source, &mut Files::of(&source, FILE))
        .await
        .expect("the archive imports");

    // Two receipts of one object are one object, at the minting key.
    let key = source.key();
    assert_eq!(
        destination.s3.objects().into_keys().collect::<Vec<_>>(),
        std::slice::from_ref(&key)
    );
    assert_eq!(destination.receipt_keys().await, [key.clone(), key]);
    assert_eq!(imported.written.get(UPLOADS), Some(&2));
    // The aborted upload carries no bytes and is left out.
    assert_eq!(imported.left.get(UPLOADS), Some(&1));

    let reader = authenticated_context(AuthzContext::single_owner(
        &source.owner,
        AuthPath::HostBearer,
    ));
    let read = destination
        .store
        .collect_verified(
            &reader,
            source.owner,
            source.blob_id,
            NonZeroU64::new(1024).expect("a bound"),
        )
        .await
        .expect("the file reads back");
    assert_eq!(read.bytes, FILE);
    assert_eq!(read.filename, "oven.pdf");
}

#[tokio::test]
async fn an_altered_file_publishes_nothing() {
    let source = Source::export().await;
    let destination = Destination::new().await;
    let mut altered = FILE.to_vec();
    altered[0] ^= 1;
    let error = destination
        .import(&source, &mut Files::of(&source, &altered))
        .await
        .expect_err("altered bytes are refused");
    assert!(
        matches!(
            error,
            ArchiveImportError::File { blob_id, source: ArchiveFileError::Altered(_) }
                if blob_id == source.blob_id
        ),
        "{error:?}"
    );
    assert!(destination.s3.objects().is_empty());
    destination.published_nothing().await;
}

#[tokio::test]
async fn a_file_the_archive_lacks_writes_nothing() {
    let source = Source::export().await;
    let destination = Destination::new().await;
    let error = destination
        .import(&source, &mut Files::new(BTreeMap::new()))
        .await
        .expect_err("a file the archive lacks is refused");
    assert!(
        matches!(error, ArchiveImportError::FileAbsent { blob_id } if blob_id == source.blob_id),
        "{error:?}"
    );
    assert!(destination.s3.requests().is_empty());
    assert_eq!(destination.memories().await, 0);
}

#[tokio::test]
async fn a_file_over_the_store_bound_is_never_read() {
    let source = Source::export().await;
    let bound = receipt(FILE).byte_len - 1;
    let destination = Destination::wired(Wiring {
        max_blob_bytes: Some(bound),
        ..Wiring::default()
    })
    .await;
    let mut files = Files::of(&source, FILE);
    let error = destination
        .import(&source, &mut files)
        .await
        .expect_err("a file over the bound is refused");
    assert!(
        matches!(
            error,
            ArchiveImportError::File {
                source: ArchiveFileError::TooLarge { max_bytes, .. },
                ..
            } if max_bytes == bound
        ),
        "{error:?}"
    );
    assert_eq!(files.reads, 0);
    assert!(destination.s3.requests().is_empty());
}

#[tokio::test]
async fn a_store_another_boot_assembled_places_nothing() {
    let source = Source::export().await;
    // The object store answers to another engine's boot authority.
    let destination = Destination::wired(Wiring {
        stranger: true,
        ..Wiring::default()
    })
    .await;
    let error = destination
        .import(&source, &mut Files::of(&source, FILE))
        .await
        .expect_err("the store is not this engine's");
    assert!(
        matches!(
            error,
            ArchiveImportError::File {
                source: ArchiveFileError::Store(_),
                ..
            }
        ),
        "{error:?}"
    );
    assert!(destination.s3.requests().is_empty());
    destination.published_nothing().await;
}

#[tokio::test]
async fn a_key_owed_for_purge_publishes_nothing() {
    let source = Source::export().await;
    let destination = Destination::new().await;
    destination.owe(&source.key()).await;
    let error = destination
        .import(&source, &mut Files::of(&source, FILE))
        .await
        .expect_err("a purge would remove the object");
    assert_eq!(
        refused(&error),
        Some(&OwnerImportRefusal::ObjectOwed {
            object_key: source.key()
        }),
        "{error:?}"
    );
    destination.published_nothing().await;
}

/// What befalls a placed object before the import commits.
#[derive(Clone, Copy)]
enum Meanwhile {
    /// Another owner's erase queues its purge.
    Owed,
    /// A purge already removed it.
    Removed,
}

impl Meanwhile {
    /// What the commit answers.
    fn refusal(self, object_key: String) -> OwnerImportRefusal {
        match self {
            Self::Owed => OwnerImportRefusal::ObjectOwed { object_key },
            Self::Removed => OwnerImportRefusal::ObjectAbsent { object_key },
        }
    }
}

/// A destination's object store, and something that befalls each object
/// it placed before the commit.
struct Racing {
    store: CitedBlobStore,
    pg: PgStorage,
    objects: ObjectsHandle,
    meanwhile: Meanwhile,
}

#[async_trait::async_trait]
impl ImportObjectStore for Racing {
    fn max_object_bytes(&self) -> u64 {
        self.store.max_object_bytes()
    }

    async fn place(
        &self,
        boot: &SystemAuthorityBinding,
        file: &ImportFile,
        bytes: Vec<u8>,
    ) -> Result<FileLocator, ArchiveFileError> {
        let locator = self.store.place(boot, file, bytes).await?;
        match self.meanwhile {
            Meanwhile::Owed => owe(&self.pg, &self.store, locator.object_key()).await,
            Meanwhile::Removed => self.objects.remove(locator.object_key()),
        }
        Ok(locator)
    }

    fn locate(
        &self,
        boot: &SystemAuthorityBinding,
        file: &ImportFile,
    ) -> Result<FileLocator, ArchiveFileError> {
        self.store.locate(boot, file)
    }

    async fn holds(&self, locator: &FileLocator) -> Result<bool, StorageError> {
        self.store.holds(locator).await
    }
}

#[tokio::test]
async fn an_object_owed_or_gone_by_the_commit_publishes_nothing() {
    for meanwhile in [Meanwhile::Owed, Meanwhile::Removed] {
        let source = Source::export().await;
        let destination = Destination::wired(Wiring {
            meanwhile: Some(meanwhile),
            ..Wiring::default()
        })
        .await;
        let error = destination
            .import(&source, &mut Files::of(&source, FILE))
            .await
            .expect_err("the commit refuses");
        assert_eq!(
            refused(&error),
            Some(&meanwhile.refusal(source.key())),
            "{error:?}"
        );
        destination.published_nothing().await;
    }
}

#[tokio::test]
async fn a_file_the_archive_declares_not_carried_reads_back_with_its_reason() {
    let source = Source::export().await;
    let destination = Destination::new().await;
    let reason = NotCarriedReason::parse("not_held").expect("a reason");
    let mut files = Files::declaring(&source, &reason);
    let imported = destination
        .import(&source, &mut files)
        .await
        .expect("the archive imports without the file");
    assert_eq!(imported.written.get(UPLOADS), Some(&2));
    assert_eq!(
        destination.receipt_keys().await,
        [source.key(), source.key()]
    );
    // Nothing was read, and nothing was asked of the object store.
    assert_eq!(files.reads, 0);
    assert!(destination.s3.requests().is_empty());

    let reader = authenticated_context(AuthzContext::single_owner(
        &source.owner,
        AuthPath::HostBearer,
    ));
    let read = destination
        .store
        .collect_verified(
            &reader,
            source.owner,
            source.blob_id,
            NonZeroU64::new(1024).expect("a bound"),
        )
        .await
        .expect_err("the file was not carried");
    assert_eq!(read, CitedBlobReadError::NotCarried { reason });

    // A declared absence is no missing object, and no object is probed.
    let report = destination
        .store
        .reconcile_owner(&reader, source.owner)
        .await
        .expect("reconcile");
    assert_eq!(report.missing_objects, 0);
    assert!(destination.s3.requests().is_empty());
}

#[tokio::test]
async fn an_archive_carrying_no_file_names_no_store_of_another_boot() {
    let source = Source::export().await;
    let destination = Destination::wired(Wiring {
        stranger: true,
        ..Wiring::default()
    })
    .await;
    let reason = NotCarriedReason::parse("not_held").expect("a reason");
    let error = destination
        .import(&source, &mut Files::declaring(&source, &reason))
        .await
        .expect_err("the store is not this engine's");
    assert!(
        matches!(
            error,
            ArchiveImportError::File {
                source: ArchiveFileError::Store(_),
                ..
            }
        ),
        "{error:?}"
    );
    destination.published_nothing().await;
}

#[tokio::test]
async fn a_file_uploaded_again_is_held_and_read_over_the_declared_reason() {
    let source = Source::export().await;
    let destination = Destination::new().await;
    let reason = NotCarriedReason::parse("not_held").expect("a reason");
    destination
        .import(&source, &mut Files::declaring(&source, &reason))
        .await
        .expect("the archive imports without the file");
    let reader = authenticated_context(AuthzContext::single_owner(
        &source.owner,
        AuthPath::HostBearer,
    ));
    let content_hash = receipt(FILE).content_hash;
    // A declared receipt holds no bytes: the client is asked for the file.
    let held = destination
        .store
        .find_held_blobs(&reader, source.owner, &[content_hash])
        .await
        .expect("held lookup");
    assert!(held.is_empty(), "{held:?}");

    destination.upload_again(&source).await;
    let held = destination
        .store
        .find_held_blobs(&reader, source.owner, &[content_hash])
        .await
        .expect("held lookup");
    assert_eq!(
        held.iter()
            .map(|held| held.cited_object_id)
            .collect::<Vec<_>>(),
        [source.blob_id]
    );
    let read = destination
        .store
        .collect_verified(
            &reader,
            source.owner,
            source.blob_id,
            NonZeroU64::new(1024).expect("a bound"),
        )
        .await
        .expect("the uploaded bytes read back");
    assert_eq!(read.bytes, FILE);
}

#[tokio::test]
async fn a_goal_publication_captures_the_file_uploaded_again() {
    let source = Source::export().await;
    let destination = Destination::new().await;
    let reason = NotCarriedReason::parse("not_held").expect("a reason");
    destination
        .import(&source, &mut Files::declaring(&source, &reason))
        .await
        .expect("the archive imports without the file");
    let uploaded = destination.upload_again(&source).await;

    let owner = authenticated_context(AuthzContext::for_subject(
        source.owner.as_user(),
        AuthPath::HostBearer,
    ));
    let mut unit = destination
        .engine
        .unit_of_work(&owner)
        .await
        .expect("a unit");
    let goal = unit
        .create_goal(GoalCreateRequest {
            owner: source.owner,
            topology: GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new())
                .expect("an unmotivated Goal"),
            title: "oven".into(),
            text: "share the oven plan".into(),
            payload: SimpleTextGoalV1 {},
            request_id: IdempotencyKey::new("oven goal").expect("a request key"),
            authorship: GoalAuthorship::User,
            author_self_perspective_id: None,
        })
        .await
        .expect("a Goal");
    unit.commit().await.expect("commit");
    let pool = destination.pg.pool_for_tests();
    let goal = GoalHandle::new(
        sqlx::query_scalar("SELECT handle FROM proxiima_core.goal WHERE t = $1")
            .bind(goal.goal_id.into_inner())
            .fetch_one(pool)
            .await
            .expect("the Goal's handle"),
    );
    let fact = MemoryId::new(
        sqlx::query_scalar("SELECT t FROM proxiima_core.memory WHERE blob_id = $1")
            .bind(source.blob_id)
            .fetch_one(pool)
            .await
            .expect("the Fact citing the file"),
    );
    destination
        .engine
        .publish_to_goal(
            &owner,
            &GoalPublicationInput {
                goal,
                memory: fact,
                permitted_use: PublicationUse::Read,
            },
        )
        .await
        .expect("publish");

    // The publication captures the receipt holding bytes, though the
    // imported ones completed later.
    let captured: Option<Uuid> = sqlx::query_scalar(
        "SELECT cited_upload_id FROM proxiima_core.goal_memory_publication
          WHERE goal_handle = $1 AND memory_t = $2",
    )
    .bind(goal.into_inner())
    .bind(fact.into_inner())
    .fetch_one(pool)
    .await
    .expect("the publication");
    assert_eq!(captured, Some(uploaded));
}

#[tokio::test]
async fn a_finish_replayed_on_a_declared_upload_is_refused() {
    let source = Source::export().await;
    let destination = Destination::new().await;
    let reason = NotCarriedReason::parse("not_held").expect("a reason");
    destination
        .import(&source, &mut Files::declaring(&source, &reason))
        .await
        .expect("the archive imports without the file");
    let writer = authenticated_context(AuthzContext::single_owner(
        &source.owner,
        AuthPath::HostBearer,
    ));
    let error = destination
        .store
        .finish_upload(
            &writer,
            source.owner,
            &source.minting.to_string(),
            source.blob_id,
        )
        .await
        .expect_err("no bytes to finish");
    assert!(
        error.to_string().contains("upload the file again"),
        "{error}"
    );
}
