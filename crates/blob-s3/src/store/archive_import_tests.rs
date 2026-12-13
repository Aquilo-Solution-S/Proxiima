//! An owner's archive with a cited file, exported from one store and
//! imported into another: the file reads back from the destination's object
//! store, and an archive whose file is altered, absent, too large, placed by
//! another boot's store, owed for purge or gone by the commit publishes
//! nothing. What an import places is leased until the drain finds it named
//! or removes it, and an erase during the import's transaction refuses it.

use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use proxiima_core::authz::{SystemAuthority, SystemAuthorityBinding};
use proxiima_core::owner_inverse::{
    EraseAuthorization, ExportAuthorization, OwnerEraseTarget, OwnerExportStream,
    OwnerExportTarget, OwnerSurfaces,
};
use proxiima_core::storage_ports::{
    CitedBlobReadError, CitedBlobReadPort, OwnerInversePort, UnnamedObjects,
};
use proxiima_core::test_fixtures::authenticated_context;
use proxiima_core::verbs::goal_write::{
    GoalAuthorship, GoalCreateRequest, GoalTopologyWrite, IdempotencyKey,
};
use proxiima_core::{
    ArchiveEntry, ArchiveFiles, ArchiveImportError, AuthPath, AuthzContext, ColdObjectStore,
    Engine, GoalHandle, GoalPublicationInput, ImportLease, MemoryId, NotCarriedReason,
    ObjectCallDeadline, ObjectStoreId, OwnerId, OwnerImportError, OwnerImportRefusal, OwnerRoles,
    PublicationUse, PurgeDeleted, SimpleTextGoalV1, SpiiceRegistry, UPLOADED_BLOB_SCHEMA_ID,
    UserId,
};
use proxiima_pg_testkit::DbGuard;
use proxiima_storage_pg::test_fixtures::{TestNote, create_user, fresh_pg};
use proxiima_storage_pg::{ColdPurgeRetryOptions, PgStorage};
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
    /// The store's call deadline, when not the default.
    call_deadline: Option<ObjectCallDeadline>,
}

/// A second store, its engine and the object store its boot wired in.
struct Destination {
    pg: PgStorage,
    engine: Engine,
    /// The boot the store answers to, for placing outside an import.
    boot: SystemAuthorityBinding,
    /// That boot's authority, for reconciling the store.
    authority: SystemAuthority,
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
        let mut store = s3.store_over(&pg, wiring.max_blob_bytes);
        if let Some(deadline) = wiring.call_deadline {
            store = store.with_call_deadline(deadline);
        }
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
            boot: authority.binding(),
            authority,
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
        let operator = AuthzContext::for_system(
            &self.authority,
            OwnerRoles::empty_for_subject(UserId::new(Uuid::now_v7())),
        );
        let stream = OwnerExportStream::parse(&source.stream).expect("a stream");
        self.engine
            .import_owner_archive(&operator, stream, files)
            .await
    }

    /// Queue a purge of `key` in this store's object store, as an erase
    /// does: a debt already there comes due now.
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

    /// `person` holds `source`'s file in this store: a completed receipt
    /// mounted from the same upload names its object.
    async fn shares(&self, source: &Source, person: UserId) {
        let pool = self.pg.pool_for_tests();
        create_user(pool, person).await.expect("person");
        let digests = receipt(FILE);
        // Raw rows: the person's own upload lane wrote these in production.
        let blob_id: Uuid = sqlx::query_scalar(
            "INSERT INTO proxiima_core.blob (schema_id, owner_id, content_hash)
             VALUES ($1, $2, $3) RETURNING blob_id",
        )
        .bind(UPLOADED_BLOB_SCHEMA_ID)
        .bind(person.into_inner())
        .bind(digests.content_hash.to_vec())
        .fetch_one(pool)
        .await
        .expect("blob");
        sqlx::query(
            "INSERT INTO proxiima_core.blob_uploads
                (owner_id, bucket, object_store, object_key, filename, mime,
                 expected_byte_len, status, blob_id, sha256, content_hash,
                 expires_at, completed_at, mounted_from_upload_id)
             VALUES ($1, 'test-bucket', $2, $3, 'oven.pdf', 'application/pdf', $4,
                     'completed', $5, $6, $7, now() + interval '1 hour', now(), $8)",
        )
        .bind(person.into_inner())
        .bind(self.store.store_id().as_str())
        .bind(source.key())
        .bind(i64::try_from(digests.byte_len).expect("length"))
        .bind(blob_id)
        .bind(digests.sha256.to_vec())
        .bind(digests.content_hash.to_vec())
        .bind(source.minting)
        .execute(pool)
        .await
        .expect("receipt");
    }

    /// The file of `source` reads back from this store.
    async fn reads_back(&self, source: &Source) {
        let reader = authenticated_context(AuthzContext::single_owner(
            &source.owner,
            AuthPath::HostBearer,
        ));
        let read = self
            .store
            .open_verified(
                &reader,
                source.owner,
                source.blob_id,
                NonZeroU64::new(1024).expect("a bound"),
            )
            .await
            .expect("the read opens")
            .collect()
            .await
            .expect("the file reads back");
        assert_eq!(read.bytes, FILE);
    }

    /// End every import lease now.
    async fn end_leases(&self) {
        sqlx::query(
            "UPDATE proxiima_core.cold_purge_pending
                SET lease_until = clock_timestamp() - interval '1 second',
                    next_attempt_at = clock_timestamp() - interval '1 second'
              WHERE import_lease IS NOT NULL",
        )
        .execute(self.pg.pool_for_tests())
        .await
        .expect("the leases end");
    }

    /// Run the purge drain over this store's objects, each deletion
    /// failing when `failing`; how many deletions it made.
    async fn drain(&self, failing: bool) -> usize {
        let objects = Arc::new(DrainedObjects {
            id: self.store.store_id().clone(),
            objects: self.s3.handle(),
            failing,
            deletions: AtomicUsize::new(0),
        });
        self.pg
            .clone()
            .with_cold(objects.clone())
            .retry_cold_object_purges(ColdPurgeRetryOptions::default())
            .await
            .expect("drain");
        objects.deletions.load(Ordering::SeqCst)
    }

    /// The purge debts on `key`: each one's lease, and whether the lease,
    /// or the debt without one, has come due.
    async fn debts(&self, key: &str) -> Vec<(Option<Uuid>, bool)> {
        sqlx::query_as(
            "SELECT import_lease, coalesce(lease_until, next_attempt_at) <= clock_timestamp()
               FROM proxiima_core.cold_purge_pending
              WHERE object_key = $1",
        )
        .bind(key)
        .fetch_all(self.pg.pool_for_tests())
        .await
        .expect("debts")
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

/// A destination's objects as the purge drain deletes them.
struct DrainedObjects {
    id: ObjectStoreId,
    objects: ObjectsHandle,
    failing: bool,
    deletions: AtomicUsize,
}

#[async_trait::async_trait]
impl ColdObjectStore for DrainedObjects {
    fn store_id(&self) -> &ObjectStoreId {
        &self.id
    }

    async fn delete(&self, key: &str) -> Result<PurgeDeleted, StorageError> {
        self.deletions.fetch_add(1, Ordering::SeqCst);
        if self.failing {
            return Err(StorageError::Unavailable("the object store refused".into()));
        }
        self.objects.remove(key);
        Ok(PurgeDeleted::from_versions(1))
    }
}

/// Queue a purge of `key` in `store`.
async fn owe(pg: &PgStorage, store: &CitedBlobStore, key: &str) {
    sqlx::query(
        "INSERT INTO proxiima_core.cold_purge_pending (object_key, owner_id, object_store)
         VALUES ($1, NULL, $2)
         ON CONFLICT (object_store, object_key) DO UPDATE
            SET enqueued_at = now(), next_attempt_at = now()",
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
        .open_verified(
            &reader,
            source.owner,
            source.blob_id,
            NonZeroU64::new(1024).expect("a bound"),
        )
        .await
        .expect("the read opens")
        .collect()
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
    assert!(
        matches!(
            error,
            ArchiveImportError::File {
                source: ArchiveFileError::Owed,
                ..
            }
        ),
        "{error:?}"
    );
    // Nothing was written to the key, and the debt stands as it was.
    assert!(destination.s3.requests().is_empty());
    assert_eq!(destination.debts(&source.key()).await, [(None, true)]);
    destination.published_nothing().await;
}

/// What befalls a placed object before the import commits.
#[derive(Clone, Copy)]
enum Meanwhile {
    /// The import's lease on it ends.
    Lapsed,
    /// A purge already removed it.
    Removed,
    /// While the import's transaction checks it, another person whose
    /// receipt names the same object is erased whole.
    Erased(OwnerId),
}

impl Meanwhile {
    /// What the commit answers.
    fn refusal(self, object_key: String) -> OwnerImportRefusal {
        match self {
            Self::Lapsed | Self::Erased(_) => OwnerImportRefusal::ObjectOwed { object_key },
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
        lease: ImportLease,
        file: &ImportFile,
        bytes: Vec<u8>,
    ) -> Result<FileLocator, ArchiveFileError> {
        let locator = self.store.place(boot, lease, file, bytes).await?;
        let key = locator.object_key();
        match self.meanwhile {
            Meanwhile::Lapsed => {
                sqlx::query(
                    "UPDATE proxiima_core.cold_purge_pending
                        SET lease_until = clock_timestamp() - interval '1 second'
                      WHERE object_key = $1",
                )
                .bind(key)
                .execute(self.pg.pool_for_tests())
                .await
                .expect("the lease ends");
            }
            Meanwhile::Removed => self.objects.remove(key),
            Meanwhile::Erased(_) => {}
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
        if let Meanwhile::Erased(owner) = self.meanwhile {
            erase(&self.pg, owner).await;
        }
        self.store.holds(locator).await
    }
}

/// Erase `owner` whole, through the owner erase verb.
async fn erase(pg: &PgStorage, owner: OwnerId) {
    let user_id = owner.as_user();
    let auth = EraseAuthorization::new_for_tests(OwnerEraseTarget::PersonalOwner {
        user_id,
        drop_event_id: "archive-import-test".into(),
    });
    let surfaces = OwnerSurfaces::for_registry(&SpiiceRegistry::new().freeze_or_panic_for_tests());
    OwnerInversePort::erase_personal_owner(pg, &auth, user_id, &surfaces)
        .await
        .expect("owner erase");
}

#[tokio::test]
async fn an_object_whose_lease_ended_or_that_is_gone_by_the_commit_publishes_nothing() {
    for meanwhile in [Meanwhile::Lapsed, Meanwhile::Removed] {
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
        // What the import placed stays leased until the drain takes it.
        let debts = destination.debts(&source.key()).await;
        assert!(matches!(debts.as_slice(), [(Some(_), _)]), "{debts:?}");
    }
}

#[tokio::test]
async fn a_placed_file_is_leased_and_its_lease_passes_to_the_next_import() {
    let source = Source::export().await;
    let destination = Destination::new().await;
    let stopped = ImportLease::new_for_tests();
    let file = ImportFile::new_for_tests(source.blob_id, source.minting, receipt(FILE));

    // An import that stops after placing leaves its lease, not yet due.
    let placed = destination
        .store
        .place(&destination.boot, stopped, &file, FILE.to_vec())
        .await
        .expect("placed");
    assert_eq!(placed.object_key(), source.key());
    assert_eq!(placed.bucket(), "test-bucket");
    assert_eq!(placed.object_store(), destination.store.store_id());
    assert_eq!(
        destination.debts(&source.key()).await,
        [(Some(stopped.id()), false)]
    );

    // The next import adopts the object and takes the lease over; its
    // commit leaves the lease to run.
    destination
        .import(&source, &mut Files::of(&source, FILE))
        .await
        .expect("the archive imports");
    let debts = destination.debts(&source.key()).await;
    assert!(
        matches!(debts.as_slice(), [(Some(lease), false)] if *lease != stopped.id()),
        "{debts:?}"
    );
}

#[tokio::test]
async fn a_committed_imports_object_outlives_its_lease() {
    let source = Source::export().await;
    let destination = Destination::new().await;
    destination
        .import(&source, &mut Files::of(&source, FILE))
        .await
        .expect("the archive imports");
    destination.end_leases().await;

    // The drain keeps what a receipt names: the debt goes, the object
    // stays, and nothing is deleted.
    assert_eq!(destination.drain(false).await, 0);
    assert!(destination.debts(&source.key()).await.is_empty());
    destination.reads_back(&source).await;
}

#[tokio::test]
async fn an_erase_during_the_import_transaction_leaves_the_committed_file() {
    let source = Source::export().await;
    let sharer = UserId::new(Uuid::now_v7());
    let destination = Destination::wired(Wiring {
        meanwhile: Some(Meanwhile::Erased(OwnerId::from(sharer))),
        ..Wiring::default()
    })
    .await;
    destination.shares(&source, sharer).await;

    // The sharer's erase owes the key while no receipt of the import is
    // visible to it. The debt joins the import's lease, which still runs,
    // and the import commits.
    destination
        .import(&source, &mut Files::of(&source, FILE))
        .await
        .expect("the archive imports");
    destination.end_leases().await;

    // The drain finds the import's receipts on the key and keeps the file.
    assert_eq!(destination.drain(false).await, 0);
    assert!(destination.debts(&source.key()).await.is_empty());
    destination.reads_back(&source).await;
}

#[tokio::test]
async fn a_lease_whose_purge_failed_is_not_taken_over() {
    let source = Source::export().await;
    let destination = Destination::new().await;
    let file = ImportFile::new_for_tests(source.blob_id, source.minting, receipt(FILE));
    destination
        .store
        .place(
            &destination.boot,
            ImportLease::new_for_tests(),
            &file,
            FILE.to_vec(),
        )
        .await
        .expect("placed");
    // The lease ends, and the drain's deletion fails: the debt backs off.
    destination.end_leases().await;
    assert_eq!(destination.drain(true).await, 1);

    let error = destination
        .store
        .place(
            &destination.boot,
            ImportLease::new_for_tests(),
            &file,
            FILE.to_vec(),
        )
        .await
        .expect_err("an ended lease is the drain's");
    assert!(matches!(error, ArchiveFileError::Owed), "{error:?}");
}

#[tokio::test]
async fn a_write_still_in_flight_lands_under_its_lease() {
    let source = Source::export().await;
    let destination = Destination::new().await;
    let file = ImportFile::new_for_tests(source.blob_id, source.minting, receipt(FILE));
    destination
        .store
        .place(
            &destination.boot,
            ImportLease::new_for_tests(),
            &file,
            FILE.to_vec(),
        )
        .await
        .expect("placed");
    // An erase owes the key while the placement's write is still in
    // flight, and the drain runs: it leaves the running lease alone.
    destination.owe(&source.key()).await;
    assert_eq!(destination.drain(false).await, 0);
    // The write lands. The key is still owed, under the running lease.
    destination.s3.handle().put(&source.key(), FILE);
    let debts = destination.debts(&source.key()).await;
    assert!(matches!(debts.as_slice(), [(Some(_), false)]), "{debts:?}");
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
        .open_verified(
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
        .open_verified(
            &reader,
            source.owner,
            source.blob_id,
            NonZeroU64::new(1024).expect("a bound"),
        )
        .await
        .expect("the read opens")
        .collect()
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

#[tokio::test]
async fn a_placement_past_its_deadline_is_abandoned_under_its_lease() {
    let source = Source::export().await;
    let destination = Destination::wired(Wiring {
        call_deadline: Some(
            ObjectCallDeadline::new(std::time::Duration::from_secs(1)).expect("a deadline"),
        ),
        ..Wiring::default()
    })
    .await;
    let _never = destination.s3.handle().hold_puts();
    let file = ImportFile::new_for_tests(source.blob_id, source.minting, receipt(FILE));

    let placed = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        destination.store.place(
            &destination.boot,
            ImportLease::new_for_tests(),
            &file,
            FILE.to_vec(),
        ),
    )
    .await
    .expect("the write is abandoned at its deadline");
    assert!(
        matches!(placed, Err(ArchiveFileError::Store(_))),
        "{placed:?}"
    );
    // The abandoned write still lands under the lease it was placed under.
    let debts = destination.debts(&source.key()).await;
    assert!(matches!(debts.as_slice(), [(Some(_), false)]), "{debts:?}");
}

/// A placement's write the store applies after its caller gave up, and after
/// the drain settled the ended lease, is bytes nothing tracks: the explicit
/// sweep of unnamed objects owes them once they are older than a lease, and
/// the drain removes them.
#[tokio::test]
async fn a_write_applied_after_its_lease_was_drained_is_owed_and_removed() {
    let source = Source::export().await;
    let destination = Destination::wired(Wiring {
        call_deadline: Some(
            ObjectCallDeadline::new(std::time::Duration::from_secs(1)).expect("a deadline"),
        ),
        ..Wiring::default()
    })
    .await;
    let release = destination.s3.handle().hold_puts();
    let file = ImportFile::new_for_tests(source.blob_id, source.minting, receipt(FILE));
    let placed = destination
        .store
        .place(
            &destination.boot,
            ImportLease::new_for_tests(),
            &file,
            FILE.to_vec(),
        )
        .await;
    assert!(
        matches!(placed, Err(ArchiveFileError::Store(_))),
        "{placed:?}"
    );

    // The lease ends and the drain settles it while the write is still held.
    destination.end_leases().await;
    assert_eq!(destination.drain(false).await, 1);
    assert!(destination.debts(&source.key()).await.is_empty());

    // The store applies the write now.
    release.notify_one();
    let patience = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !destination.s3.objects().contains_key(&source.key()) {
        assert!(std::time::Instant::now() < patience, "the held write lands");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let found = destination
        .store
        .reconcile_all(&destination.authority, UnnamedObjects::Owe)
        .await
        .expect("reconciled");
    assert_eq!(
        (found.newly_owed_objects, found.orphan_objects),
        (1, 0),
        "{found:?}"
    );
    assert_eq!(destination.drain(false).await, 1);
    assert!(!destination.s3.objects().contains_key(&source.key()));
}

/// An old canonical object that no row and no debt names, such as one
/// uploaded after the point a PostgreSQL-only restore went back to, stays in
/// place and is reported as an orphan unless the caller asks for the sweep,
/// which owes it so the drain removes it
/// (`Proxiima.ObjectMaintenance.reconcileCanonical`).
#[tokio::test]
async fn an_old_unnamed_object_is_removed_only_by_the_explicit_sweep() {
    let destination = Destination::wired(Wiring::default()).await;
    let key = format!("objects/{}", Uuid::now_v7());
    destination.s3.handle().put(&key, FILE);

    let found = destination
        .store
        .reconcile_all(&destination.authority, UnnamedObjects::Keep)
        .await
        .expect("reconciled");
    assert_eq!(
        (found.newly_owed_objects, found.orphan_objects),
        (0, 1),
        "{found:?}"
    );
    assert!(destination.debts(&key).await.is_empty());
    assert_eq!(destination.drain(false).await, 0);
    assert!(destination.s3.objects().contains_key(&key));

    let swept = destination
        .store
        .reconcile_all(&destination.authority, UnnamedObjects::Owe)
        .await
        .expect("swept");
    assert_eq!(
        (swept.newly_owed_objects, swept.orphan_objects),
        (1, 0),
        "{swept:?}"
    );
    assert_eq!(destination.drain(false).await, 1);
    assert!(!destination.s3.objects().contains_key(&key));
}
