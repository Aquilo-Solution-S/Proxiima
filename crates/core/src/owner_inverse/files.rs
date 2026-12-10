//! The files an owner export names. A completed upload's receipt travels in
//! the stream; its bytes travel beside it, as an archive's `files/<blob_id>`
//! entry. The engine has its own object store check and place each object
//! ([`ImportObjectStore`]) before the import writes the receipts that name
//! it, at the place the store gave.
//!
//! The upload receipts are the one surface whose rows need a place a store
//! gives: the export carries no object coordinates, because they are the
//! source store's.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};
use uuid::Uuid;

use super::OwnerImportRefusal;
use super::import::StagedSurface;
use crate::authz::SystemAuthorityBinding;
use crate::spiice::spiice0::{BLOBS_TABLE, UPLOADS_TABLE};
use crate::{CompletedBlobDigests, FileLocator, StorageError, UPLOADED_BLOB_SCHEMA_ID};

/// A completed receipt's disposition: why its bytes are not in this store,
/// when the archive it was imported from declared them not carried, and
/// empty for a receipt whose bytes the store holds.
pub const NOT_CARRIED_COLUMN: &str = "not_carried";

/// The status of a receipt whose bytes the upload published.
pub(super) const COMPLETED: &str = "completed";

/// The statuses of receipts whose upload published no bytes.
const NEVER_COMPLETED: [&str; 3] = ["pending", "aborted", "expired"];

/// One object the stream's completed uploads name: the blob whose archive
/// entry carries its bytes, the upload that minted it, and what its receipts
/// record about the bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImportFile {
    blob_id: Uuid,
    minting_upload_id: Uuid,
    digests: CompletedBlobDigests,
}

impl ImportFile {
    /// Test-only constructor. Staging a stream is the production one.
    #[cfg(any(test, feature = "testkit"))]
    #[must_use]
    pub const fn new_for_tests(
        blob_id: Uuid,
        minting_upload_id: Uuid,
        digests: CompletedBlobDigests,
    ) -> Self {
        Self {
            blob_id,
            minting_upload_id,
            digests,
        }
    }

    /// The blob the receipts cite, which names the archive entry
    /// `files/<blob_id>`.
    #[must_use]
    pub const fn blob_id(&self) -> Uuid {
        self.blob_id
    }

    /// The upload that minted the object, which names its canonical key.
    #[must_use]
    pub const fn minting_upload_id(&self) -> Uuid {
        self.minting_upload_id
    }

    /// The length and digests the bytes must have.
    #[must_use]
    pub const fn digests(&self) -> CompletedBlobDigests {
        self.digests
    }
}

/// Why an archive did not carry a file it names, as the archive declares
/// it: a short lowercase word such as `not_held` or `altered`. The writer of
/// the archive owns the set, so any such word is kept as it was written.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NotCarriedReason(String);

/// The longest [`NotCarriedReason`], in bytes.
pub const NOT_CARRIED_REASON_MAX_BYTES: usize = 64;

/// Why a text is not a [`NotCarriedReason`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("a reason is 1 to {NOT_CARRIED_REASON_MAX_BYTES} of [a-z0-9_], starting with a letter")]
pub struct NotCarriedReasonError;

impl NotCarriedReason {
    /// # Errors
    ///
    /// [`NotCarriedReasonError`] for text that is not one short lowercase
    /// word.
    pub fn parse(text: &str) -> Result<Self, NotCarriedReasonError> {
        let word = text.len() <= NOT_CARRIED_REASON_MAX_BYTES
            && text.starts_with(|c: char| c.is_ascii_lowercase())
            && text
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
        if word {
            Ok(Self(text.to_owned()))
        } else {
            Err(NotCarriedReasonError)
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for NotCarriedReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// What an owner archive holds for one blob its receipts name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchiveEntry {
    /// The archive carries the file's bytes.
    Carried,
    /// The archive declares it did not carry the file, and why.
    NotCarried(NotCarriedReason),
    /// The archive neither carries the file nor declares it missing.
    Absent,
}

/// One import's hold on the objects it places before its receipts name
/// them. The engine mints one per import.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImportLease(Uuid);

impl ImportLease {
    pub(crate) fn mint() -> Self {
        Self(Uuid::now_v7())
    }

    /// Test-only constructor. The engine is the production mint.
    #[cfg(any(test, feature = "testkit"))]
    #[must_use]
    pub fn new_for_tests() -> Self {
        Self::mint()
    }

    /// The id the purge queue marks the lease's debts with.
    #[must_use]
    pub const fn id(self) -> Uuid {
        self.0
    }
}

/// Which digest of an archive file differs from its receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveFileDigest {
    ContentHash,
    Sha256,
}

/// Why an object store did not place an archive file. Each refusal of the
/// bytes is decided before the store is written to.
#[derive(Debug, thiserror::Error)]
pub enum ArchiveFileError {
    #[error("the archive file's length differs from its receipt")]
    WrongLength,
    #[error("the archive file's bytes differ from its receipt: {0:?}")]
    Altered(ArchiveFileDigest),
    #[error("the archive file is {byte_len} bytes; this store holds at most {max_bytes}")]
    TooLarge { byte_len: u64, max_bytes: u64 },
    /// The purge queue owes the file's key, or an import's lease on it has
    /// ended and the drain has yet to settle it: import again once the drain
    /// has run.
    #[error("the archive file's key is owed for purge")]
    Owed,
    /// The file was not placed: the store is not the one this engine's boot
    /// assembled, or it failed.
    #[error(transparent)]
    Store(#[from] StorageError),
}

/// The files of one owner archive, each named by the blob it carries.
pub trait ArchiveFiles: Send {
    /// What the archive holds for `blob_id`.
    fn entry(&self, blob_id: Uuid) -> ArchiveEntry;

    /// The bytes of `blob_id`'s file, at most `max_bytes` of them, so a
    /// file longer than its receipt costs no more than one byte over it.
    fn read(
        &mut self,
        blob_id: Uuid,
        max_bytes: u64,
    ) -> impl Future<Output = Result<Vec<u8>, std::io::Error>> + Send;
}

/// The object store the boot assembled beside an engine
/// ([`crate::Engine::with_import_object_store`]), as an import of an owner
/// archive places its files in it.
#[async_trait::async_trait]
pub trait ImportObjectStore: Send + Sync {
    /// The most bytes one object here may hold.
    fn max_object_bytes(&self) -> u64;

    /// Check `bytes` against `file`'s receipt, then place them at the
    /// canonical key of the upload that minted it, adopting an identical
    /// object already there.
    ///
    /// Every key is placed under `lease`: a purge debt that no drain takes
    /// before the lease ends, a day after its latest placement, whatever
    /// becomes of the import; the drain then removes the object unless a
    /// receipt names it. So what a refused or stopped import placed is
    /// purged, a write still in flight lands while the lease runs, and what a
    /// committed import names stays.
    ///
    /// # Errors
    ///
    /// [`ArchiveFileError::Owed`] for a key the purge queue owes, and
    /// [`ArchiveFileError::Store`] unless `boot` is the boot this store was
    /// bound to, and when the store failed or holds other bytes at the
    /// key; the other variants refuse the bytes.
    async fn place(
        &self,
        boot: &SystemAuthorityBinding,
        lease: ImportLease,
        file: &ImportFile,
        bytes: Vec<u8>,
    ) -> Result<FileLocator, ArchiveFileError>;

    /// The place `file`'s object has in this store, placed or not.
    ///
    /// # Errors
    ///
    /// [`ArchiveFileError::Store`] unless `boot` is the boot this store was
    /// bound to.
    fn locate(
        &self,
        boot: &SystemAuthorityBinding,
        file: &ImportFile,
    ) -> Result<FileLocator, ArchiveFileError>;

    /// Whether an object is at `locator` now.
    ///
    /// # Errors
    ///
    /// A storage error when the store could not answer.
    async fn holds(&self, locator: &FileLocator) -> Result<bool, StorageError>;
}

/// Why an owner archive was not imported. No row was published; an object
/// placed under the import's lease before the refusal comes due for purge.
#[derive(Debug, thiserror::Error)]
pub enum ArchiveImportError {
    #[error("the archive carries no file for blob {blob_id} and does not declare it missing")]
    FileAbsent { blob_id: Uuid },
    #[error("the archive's file for blob {blob_id} could not be read: {source}")]
    ReadFile {
        blob_id: Uuid,
        #[source]
        source: std::io::Error,
    },
    #[error("the archive's file for blob {blob_id} was not placed: {source}")]
    File {
        blob_id: Uuid,
        #[source]
        source: ArchiveFileError,
    },
    #[error(transparent)]
    Import(#[from] super::OwnerImportError),
}

/// Where an object of an import lives in the engine's object store, and why
/// its bytes are not there when the archive declared them not carried.
#[derive(Debug)]
struct Placement {
    locator: FileLocator,
    not_carried: Option<NotCarriedReason>,
}

/// Where the engine's object store placed each object of an import, by the
/// upload that minted it. Only the engine fills it, from
/// [`ImportObjectStore::place`] and [`ImportObjectStore::locate`].
#[derive(Debug, Default)]
pub(crate) struct FilePlacements {
    by_minting_upload: BTreeMap<Uuid, Placement>,
}

impl FilePlacements {
    /// Record where `file`'s object was placed.
    pub(crate) fn place(&mut self, file: &ImportFile, locator: FileLocator) {
        self.by_minting_upload.insert(
            file.minting_upload_id,
            Placement {
                locator,
                not_carried: None,
            },
        );
    }

    /// Record that the archive declared `file` not carried, for `reason`:
    /// its receipts are written at `locator`, the place its object would
    /// have, and a read of it answers that it was not carried, with the
    /// reason.
    /// Each object placed in the store, once: not the declared ones.
    pub(crate) fn placed(&self) -> Vec<FileLocator> {
        self.by_minting_upload
            .values()
            .filter(|placement| placement.not_carried.is_none())
            .map(|placement| placement.locator.clone())
            .collect()
    }

    pub(crate) fn declare_not_carried(
        &mut self,
        file: &ImportFile,
        locator: FileLocator,
        reason: NotCarriedReason,
    ) {
        self.by_minting_upload.insert(
            file.minting_upload_id,
            Placement {
                locator,
                not_carried: Some(reason),
            },
        );
    }
}

/// The objects an import's completed receipts name, each placed by the
/// engine's object store: what storage locks, checks against the purge
/// queue and asks the store about inside the import's transaction.
pub struct PlacedObjects<'store> {
    /// The store the objects were placed in, and the lease they were
    /// placed under; none for an import whose stream names no file.
    placed: Option<(&'store dyn ImportObjectStore, ImportLease)>,
    locators: Vec<FileLocator>,
}

impl<'store> PlacedObjects<'store> {
    /// No object: an import whose stream names no file.
    pub(crate) const fn none() -> Self {
        Self {
            placed: None,
            locators: Vec::new(),
        }
    }

    pub(crate) fn placed(
        store: &'store dyn ImportObjectStore,
        lease: ImportLease,
        placements: &FilePlacements,
    ) -> Self {
        Self {
            placed: Some((store, lease)),
            locators: placements.placed(),
        }
    }

    /// The lease the objects were placed under: the import's own debts,
    /// which its commit holds while they run rather than refuses.
    #[must_use]
    pub fn lease(&self) -> Option<ImportLease> {
        self.placed.map(|(_, lease)| lease)
    }

    /// Each placed object, once.
    #[must_use]
    pub fn locators(&self) -> &[FileLocator] {
        &self.locators
    }

    /// The first placed object the store no longer holds.
    ///
    /// # Errors
    ///
    /// A storage error when the store could not answer.
    pub async fn first_absent(&self) -> Result<Option<&FileLocator>, StorageError> {
        let Some((store, _)) = self.placed else {
            return Ok(None);
        };
        for locator in &self.locators {
            if !store.holds(locator).await? {
                return Ok(Some(locator));
            }
        }
        Ok(None)
    }
}

impl std::fmt::Debug for PlacedObjects<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PlacedObjects")
            .field("lease", &self.lease())
            .field("locators", &self.locators)
            .finish_non_exhaustive()
    }
}

/// The stream's upload receipts, split by what each carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StreamUploads {
    /// The completed receipts, written once their object has a place.
    completed: StagedSurface,
    /// One per minted object, in minting order.
    files: Vec<ImportFile>,
    /// The receipts of uploads that never completed. They carry no bytes:
    /// storage reads them through the row contract and leaves them out, so
    /// nothing here can resume them.
    never_completed: StagedSurface,
}

impl StreamUploads {
    pub(super) fn files(&self) -> &[ImportFile] {
        &self.files
    }

    /// The completed receipts, each with the locator of its object, and
    /// the receipts left out.
    ///
    /// # Errors
    ///
    /// [`OwnerImportRefusal::UnplacedFile`] for an object `placements` does
    /// not place.
    pub(super) fn placed(
        self,
        placements: &FilePlacements,
    ) -> Result<(StagedSurface, StagedSurface), OwnerImportRefusal> {
        let Self {
            mut completed,
            files,
            never_completed,
        } = self;
        for row in completed.rows_mut() {
            let minting = minting_upload_id(row)?;
            let Some(Placement {
                locator,
                not_carried,
            }) = placements.by_minting_upload.get(&minting)
            else {
                let blob_id = files
                    .iter()
                    .find(|file| file.minting_upload_id == minting)
                    .map_or(minting, |file| file.blob_id);
                return Err(OwnerImportRefusal::UnplacedFile { blob_id });
            };
            for (column, value) in [
                ("object_store", locator.object_store().as_str()),
                ("bucket", locator.bucket()),
                ("object_key", locator.object_key()),
            ] {
                row.insert(column.to_owned(), Value::String(value.to_owned()));
            }
            if let Some(reason) = not_carried {
                row.insert(
                    NOT_CARRIED_COLUMN.to_owned(),
                    Value::String(reason.as_str().to_owned()),
                );
            }
        }
        Ok((completed, never_completed))
    }
}

/// Whether a row of the upload receipts is a completed one.
pub(super) fn is_completed(row: &Value) -> bool {
    row.get("status").and_then(Value::as_str) == Some(COMPLETED)
}

/// Take the upload receipts out of `staged`: the completed ones with the
/// objects they name, and the rest.
///
/// # Errors
///
/// [`OwnerImportRefusal::BadValue`] for a receipt of a status this store
/// does not have, or a completed one without the blob, length or digests
/// its object needs, and [`OwnerImportRefusal::BrokenRule`] for receipts
/// that disagree with their blob or with each other about one object, and
/// for a kept row citing an uploaded file no completed receipt holds
/// (`Proxiima.Citations.selectUpload`).
pub(super) fn split_uploads(
    staged: &mut Vec<StagedSurface>,
) -> Result<Option<StreamUploads>, OwnerImportRefusal> {
    let uploads = staged
        .iter()
        .position(|surface| surface.surface().table == UPLOADS_TABLE)
        .map(|at| staged.remove(at));
    let blobs = stream_blobs(staged)?;
    let Some(mut uploads) = uploads else {
        cited_uploads_complete(staged, &blobs, &BTreeSet::new())?;
        return Ok(None);
    };
    let mut completed_rows = Vec::new();
    let mut never_completed_rows = Vec::new();
    for row in std::mem::take(uploads.rows_mut()) {
        match row.get("status").and_then(Value::as_str) {
            Some(COMPLETED) => completed_rows.push(row),
            Some(status) if NEVER_COMPLETED.contains(&status) => never_completed_rows.push(row),
            _ => return Err(bad_value("status")),
        }
    }
    let mut files: BTreeMap<Uuid, ImportFile> = BTreeMap::new();
    for row in &completed_rows {
        let file = ImportFile {
            blob_id: uuid(row, "blob_id")?,
            minting_upload_id: minting_upload_id(row)?,
            digests: CompletedBlobDigests {
                byte_len: row
                    .get("expected_byte_len")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| bad_value("expected_byte_len"))?,
                sha256: digest(row, "sha256")?,
                content_hash: digest(row, "content_hash")?,
            },
        };
        if blobs.get(&file.blob_id).map(|blob| blob.content_hash) != Some(file.digests.content_hash)
        {
            return Err(broken("a completed upload's content hash is its blob's"));
        }
        if files
            .insert(file.minting_upload_id, file)
            .is_some_and(|other| other != file)
        {
            return Err(broken("the receipts of one minted object name one content"));
        }
    }
    let backed = files.values().map(|file| file.blob_id).collect();
    cited_uploads_complete(staged, &blobs, &backed)?;
    let mut never_completed = uploads.clone();
    *never_completed.rows_mut() = never_completed_rows;
    *uploads.rows_mut() = completed_rows;
    Ok(Some(StreamUploads {
        completed: uploads,
        files: files.into_values().collect(),
        never_completed,
    }))
}

/// What a blob row of the stream says about its bytes.
struct StreamBlob {
    content_hash: [u8; 32],
    /// Whether an upload holds the bytes, so a read needs a completed one.
    uploaded: bool,
}

/// Each blob row of the stream, by blob id.
fn stream_blobs(
    staged: &[StagedSurface],
) -> Result<BTreeMap<Uuid, StreamBlob>, OwnerImportRefusal> {
    let bad = |column: &str| OwnerImportRefusal::BadValue {
        table: BLOBS_TABLE.to_owned(),
        column: column.to_owned(),
    };
    let mut blobs = BTreeMap::new();
    for row in staged
        .iter()
        .filter(|surface| surface.surface().table == BLOBS_TABLE)
        .flat_map(StagedSurface::rows)
    {
        let blob_id = row
            .get("blob_id")
            .and_then(Value::as_str)
            .and_then(|id| id.parse().ok())
            .ok_or_else(|| bad("blob_id"))?;
        let content_hash = hex32(row.get("content_hash")).ok_or_else(|| bad("content_hash"))?;
        let uploaded =
            row.get("schema_id").and_then(Value::as_str) == Some(UPLOADED_BLOB_SCHEMA_ID);
        blobs.insert(
            blob_id,
            StreamBlob {
                content_hash,
                uploaded,
            },
        );
    }
    Ok(blobs)
}

/// Every kept row that cites an uploaded file cites one a completed
/// receipt of the stream holds: a read of the file needs one.
fn cited_uploads_complete(
    staged: &[StagedSurface],
    blobs: &BTreeMap<Uuid, StreamBlob>,
    backed: &BTreeSet<Uuid>,
) -> Result<(), OwnerImportRefusal> {
    let unbacked = staged
        .iter()
        .filter(|surface| {
            surface.surface().table != BLOBS_TABLE
                && !matches!(
                    surface.surface().import,
                    crate::spiice::ImportRule::Left { .. }
                )
        })
        .flat_map(StagedSurface::rows)
        .filter_map(|row| row.get("blob_id")?.as_str()?.parse::<Uuid>().ok())
        .any(|blob_id| {
            blobs.get(&blob_id).is_some_and(|blob| blob.uploaded) && !backed.contains(&blob_id)
        });
    if unbacked {
        return Err(broken("a cited uploaded file has a completed upload"));
    }
    Ok(())
}

/// The upload whose canonical key holds a receipt's bytes: the one it was
/// mounted from, or its own.
fn minting_upload_id(row: &Map<String, Value>) -> Result<Uuid, OwnerImportRefusal> {
    match row.get("mounted_from_upload_id") {
        Some(Value::Null) | None => uuid(row, "upload_id"),
        Some(_) => uuid(row, "mounted_from_upload_id"),
    }
}

fn uuid(row: &Map<String, Value>, column: &str) -> Result<Uuid, OwnerImportRefusal> {
    row.get(column)
        .and_then(Value::as_str)
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| bad_value(column))
}

fn digest(row: &Map<String, Value>, column: &str) -> Result<[u8; 32], OwnerImportRefusal> {
    hex32(row.get(column)).ok_or_else(|| bad_value(column))
}

/// A 32-byte `bytea` as the export writes it: `\x` and 64 hex digits.
fn hex32(value: Option<&Value>) -> Option<[u8; 32]> {
    let hex = value?.as_str()?.strip_prefix("\\x")?;
    if hex.len() != 64 {
        return None;
    }
    let (pairs, []) = hex.as_bytes().as_chunks::<2>() else {
        return None;
    };
    let mut bytes = [0_u8; 32];
    for (byte, pair) in bytes.iter_mut().zip(pairs) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(bytes)
}

fn bad_value(column: &str) -> OwnerImportRefusal {
    OwnerImportRefusal::BadValue {
        table: UPLOADS_TABLE.to_owned(),
        column: column.to_owned(),
    }
}

fn broken(rule: &str) -> OwnerImportRefusal {
    OwnerImportRefusal::BrokenRule {
        table: UPLOADS_TABLE.to_owned(),
        rule: rule.to_owned(),
    }
}
