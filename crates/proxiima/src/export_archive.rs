use std::io::{self, Read, Seek};

use proxiima_core::ArchiveFiles;
use proxiima_core::OwnerImportRefusal;
use proxiima_core::owner_inverse::OwnerExportStream;
use zip::{ZipArchive, read::ZipReadOptions};

/// Declared name of the engine stream inside an owner export archive.
pub const OWNER_EXPORT_ENTRY: &str = "export.jsonl";

/// Why the facade could not read the engine stream from an export archive.
#[derive(Debug, thiserror::Error)]
pub enum OwnerExportArchiveError {
    #[error("invalid owner export ZIP: {0}")]
    InvalidZip(#[source] io::Error),
    #[error("the owner export ZIP contains duplicate entry names")]
    DuplicateEntry,
    #[error("the owner export ZIP has no {OWNER_EXPORT_ENTRY} entry")]
    MissingStream,
    #[error("the {OWNER_EXPORT_ENTRY} entry must be a regular file")]
    StreamNotAFile,
    #[error("could not read {OWNER_EXPORT_ENTRY}: {0}")]
    ReadStream(#[source] io::Error),
    /// The entry's first line is no readable engine header: home metadata
    /// from an older archive layout, a record of another kind, a damaged
    /// header or an empty entry. The stream's own refusal says which.
    #[error("{OWNER_EXPORT_ENTRY} does not start with a readable engine export header: {0}")]
    FirstRecord(#[source] OwnerImportRefusal),
    #[error(transparent)]
    InvalidStream(OwnerImportRefusal),
}

/// One owner export archive: its engine stream, parsed, and its files.
#[derive(Debug)]
pub struct OwnerExportArchive<R> {
    stream: OwnerExportStream,
    files: ArchiveFileEntries<R>,
}

impl<R> OwnerExportArchive<R> {
    #[must_use]
    pub const fn stream(&self) -> &OwnerExportStream {
        &self.stream
    }

    /// The stream and the files for
    /// [`crate::Engine::import_owner_archive`].
    #[must_use]
    pub fn into_parts(self) -> (OwnerExportStream, ArchiveFileEntries<R>) {
        (self.stream, self.files)
    }
}

/// Open an owner export ZIP: read the engine JSON Lines stream and parse it,
/// and keep the archive to read its files from.
///
/// Entries are opened only by their exact names: [`OWNER_EXPORT_ENTRY`],
/// and [`FILES_PREFIX`] followed by a blob id. No archive path is
/// extracted, and other entries, the descriptive metadata included, are
/// ignored. The decompressed stream is held in memory while it is parsed;
/// a file is read only when an import places it.
///
/// # Errors
///
/// Returns [`OwnerExportArchiveError`] for an invalid ZIP, duplicate entry
/// names, an absent or unreadable engine entry, an entry that does not start
/// with the engine header, or an invalid stream.
pub fn open_owner_export_archive<R: Read + Seek>(
    source: R,
) -> Result<OwnerExportArchive<R>, OwnerExportArchiveError> {
    let invalid_zip = |err: zip::result::ZipError| OwnerExportArchiveError::InvalidZip(err.into());
    let mut archive = ZipArchive::new(source).map_err(invalid_zip)?;
    if archive.has_duplicate_names() {
        return Err(OwnerExportArchiveError::DuplicateEntry);
    }
    let bytes = read_stream(&mut archive)?;
    let stream = OwnerExportStream::parse(&bytes).map_err(|refusal| match refusal {
        OwnerImportRefusal::NoHeader | OwnerImportRefusal::NotARecord { line: 0, .. } => {
            OwnerExportArchiveError::FirstRecord(refusal)
        }
        refusal => OwnerExportArchiveError::InvalidStream(refusal),
    })?;
    Ok(OwnerExportArchive {
        stream,
        files: ArchiveFileEntries {
            archive: Some(archive),
        },
    })
}

fn read_stream<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
) -> Result<Vec<u8>, OwnerExportArchiveError> {
    let index = archive
        .index_for_name_raw(OWNER_EXPORT_ENTRY.as_bytes())
        .ok_or(OwnerExportArchiveError::MissingStream)?;
    let mut stream = archive
        .by_index_with_options(
            index,
            ZipReadOptions::new().enforce_header_consistency(true),
        )
        .map_err(|err| OwnerExportArchiveError::InvalidZip(err.into()))?;
    if !stream.is_file() {
        return Err(OwnerExportArchiveError::StreamNotAFile);
    }

    let mut bytes = Vec::new();
    stream
        .read_to_end(&mut bytes)
        .map_err(OwnerExportArchiveError::ReadStream)?;
    Ok(bytes)
}

/// The prefix of the entry holding one completed upload's bytes, followed
/// by its blob id.
pub const FILES_PREFIX: &str = "files/";

/// The files of an owner export archive, each the entry [`FILES_PREFIX`]
/// followed by the blob id it carries.
#[derive(Debug)]
pub struct ArchiveFileEntries<R> {
    /// Taken while a read runs off the async runtime.
    archive: Option<ZipArchive<R>>,
}

impl<R: Read + Seek> ArchiveFileEntries<R> {
    fn index(&self, blob_id: uuid::Uuid) -> Option<usize> {
        self.archive
            .as_ref()?
            .index_for_name_raw(format!("{FILES_PREFIX}{blob_id}").as_bytes())
    }
}

impl<R: Read + Seek + Send + 'static> ArchiveFiles for ArchiveFileEntries<R> {
    fn holds(&self, blob_id: uuid::Uuid) -> bool {
        self.index(blob_id).is_some()
    }

    async fn read(&mut self, blob_id: uuid::Uuid, max_bytes: u64) -> io::Result<Vec<u8>> {
        let index = self
            .index(blob_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such file entry"))?;
        let mut archive = self
            .archive
            .take()
            .ok_or_else(|| io::Error::other("an earlier read of the archive did not finish"))?;
        let (archive, read) = tokio::task::spawn_blocking(move || {
            let read = read_file(&mut archive, index, max_bytes);
            (archive, read)
        })
        .await
        .map_err(io::Error::other)?;
        self.archive = Some(archive);
        read
    }
}

fn read_file<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    index: usize,
    max_bytes: u64,
) -> io::Result<Vec<u8>> {
    let entry = archive
        .by_index_with_options(
            index,
            ZipReadOptions::new().enforce_header_consistency(true),
        )
        .map_err(io::Error::from)?;
    if !entry.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "a file entry must be a regular file",
        ));
    }
    let mut bytes = Vec::new();
    entry.take(max_bytes).read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::{Cursor, Write};

    use super::*;
    use crate::{
        OwnerExportHeader, OwnerExportRecord, OwnerExportTarget, OwnerExportTrailer, OwnerId,
        UserId,
    };

    fn zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .large_file(true);
        for &(name, bytes) in entries {
            writer.start_file(name, options).unwrap();
            writer.write_all(bytes).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    /// The smallest complete engine stream: a header and a trailer that
    /// counts no pins.
    fn engine_stream() -> (Vec<u8>, OwnerId) {
        let person = UserId::new(uuid::Uuid::now_v7());
        let owner = OwnerId::from(person);
        let header = OwnerExportRecord::Header(OwnerExportHeader {
            operation_id: uuid::Uuid::now_v7(),
            target: OwnerExportTarget::PersonalOwner { user_id: person },
            owner,
            store_number: 0,
            derived_requester: None,
            derived_auth_path: "system".to_owned(),
            exported_at: time::OffsetDateTime::UNIX_EPOCH,
        });
        let trailer = OwnerExportRecord::Trailer(OwnerExportTrailer {
            counts: BTreeMap::from([(proxiima_core::owner_inverse::EDGES_COUNT_KEY.to_owned(), 0)]),
        });
        let mut stream = header.to_jsonl_line().unwrap();
        stream.extend(trailer.to_jsonl_line().unwrap());
        (stream, owner)
    }

    #[test]
    fn reads_only_the_exact_engine_entry_in_a_deflated_zip64() {
        let (stream, owner) = engine_stream();
        let archive = zip(&[
            ("home.json", b"ignored"),
            ("../export.jsonl", b"ignored"),
            (OWNER_EXPORT_ENTRY, &stream),
        ]);
        let parsed = open_owner_export_archive(Cursor::new(archive)).unwrap();
        assert_eq!(parsed.stream().header().owner, owner);
    }

    #[tokio::test]
    async fn reads_a_file_by_its_blob_up_to_the_bound_it_is_given() {
        let (stream, _) = engine_stream();
        let blob_id = uuid::Uuid::now_v7();
        let entry = format!("{FILES_PREFIX}{blob_id}");
        let archive = zip(&[
            (OWNER_EXPORT_ENTRY, &stream),
            (entry.as_str(), b"the oven plan"),
            ("files/elsewhere/../x", b"ignored"),
        ]);
        let (_, mut files) = open_owner_export_archive(Cursor::new(archive))
            .unwrap()
            .into_parts();
        assert!(files.holds(blob_id));
        assert!(!files.holds(uuid::Uuid::now_v7()));
        assert_eq!(files.read(blob_id, 100).await.unwrap(), b"the oven plan");
        assert_eq!(files.read(blob_id, 4).await.unwrap(), b"the ");
    }

    #[test]
    fn rejects_a_malformed_zip() {
        assert!(matches!(
            open_owner_export_archive(Cursor::new(b"not a zip")),
            Err(OwnerExportArchiveError::InvalidZip(_))
        ));
    }

    #[test]
    fn requires_the_exact_entry_name() {
        let archive = zip(&[("folder/export.jsonl", b"ignored")]);
        assert!(matches!(
            open_owner_export_archive(Cursor::new(archive)),
            Err(OwnerExportArchiveError::MissingStream)
        ));
    }

    #[test]
    fn rejects_duplicate_names() {
        let another_name = "second.jsonl";
        let mut archive = zip(&[(OWNER_EXPORT_ENTRY, b"one"), (another_name, b"two")]);
        // The writer refuses duplicates. Rename the second entry in both ZIP headers.
        let offsets: Vec<_> = archive
            .windows(another_name.len())
            .enumerate()
            .filter_map(|(offset, name)| (name == another_name.as_bytes()).then_some(offset))
            .collect();
        assert_eq!(offsets.len(), 2);
        for offset in offsets {
            archive[offset..offset + another_name.len()]
                .copy_from_slice(OWNER_EXPORT_ENTRY.as_bytes());
        }
        assert!(matches!(
            open_owner_export_archive(Cursor::new(archive)),
            Err(OwnerExportArchiveError::DuplicateEntry)
        ));
    }

    #[test]
    fn rejects_a_symlink_in_place_of_the_engine_entry() {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .add_symlink(
                OWNER_EXPORT_ENTRY,
                "another.jsonl",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
        let archive = writer.finish().unwrap();
        assert!(matches!(
            open_owner_export_archive(archive),
            Err(OwnerExportArchiveError::StreamNotAFile)
        ));
    }

    #[test]
    fn rejects_a_corrupt_entry() {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let payload = b"engine payload";
        writer
            .start_file(
                OWNER_EXPORT_ENTRY,
                zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Stored),
            )
            .unwrap();
        writer.write_all(payload).unwrap();
        let mut archive = writer.finish().unwrap().into_inner();
        let offset = archive
            .windows(payload.len())
            .position(|bytes| bytes == payload)
            .unwrap();
        archive[offset] ^= 1;
        assert!(matches!(
            open_owner_export_archive(Cursor::new(archive)),
            Err(OwnerExportArchiveError::ReadStream(_))
        ));
    }

    #[test]
    fn names_home_metadata_ahead_of_the_header_as_an_old_first_record() {
        let (stream, _) = engine_stream();
        let mut old = b"{\"record\":\"home\",\"name\":\"Ada\"}\n".to_vec();
        old.extend(stream);
        for (entry, cause) in [
            (old.as_slice(), "line 0 is not an owner export record"),
            (b"".as_slice(), "the stream does not start with a header"),
        ] {
            let archive = zip(&[(OWNER_EXPORT_ENTRY, entry)]);
            let error = open_owner_export_archive(Cursor::new(archive)).unwrap_err();
            assert!(matches!(error, OwnerExportArchiveError::FirstRecord(_)));
            let source = std::error::Error::source(&error)
                .and_then(|source| source.downcast_ref::<OwnerImportRefusal>())
                .expect("the typed refusal is the error's source");
            assert!(source.to_string().starts_with(cause), "{source}");
        }
    }

    #[test]
    fn names_a_cut_stream_by_its_refusal() {
        let (stream, _) = engine_stream();
        let header_only = stream
            .split_inclusive(|&byte| byte == b'\n')
            .next()
            .unwrap();
        let archive = zip(&[(OWNER_EXPORT_ENTRY, header_only)]);
        assert!(matches!(
            open_owner_export_archive(Cursor::new(archive)),
            Err(OwnerExportArchiveError::InvalidStream(
                OwnerImportRefusal::NoTrailer
            ))
        ));
    }
}
