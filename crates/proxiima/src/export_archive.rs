use std::io::{self, Read, Seek};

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

/// Read the engine JSON Lines stream from an owner export ZIP and parse it.
///
/// Only the entry named [`OWNER_EXPORT_ENTRY`] is opened, by its exact name;
/// no archive path is extracted, and other entries, the descriptive
/// metadata included, are ignored. The decompressed entry is held in memory
/// while it is parsed. Pass the stream to
/// [`crate::Engine::import_owner_stream`] for staging and the transactional
/// import.
///
/// # Errors
///
/// Returns [`OwnerExportArchiveError`] for an invalid ZIP, duplicate entry
/// names, an absent or unreadable engine entry, an entry that does not start
/// with the engine header, or an invalid stream.
pub fn parse_owner_export_archive(
    source: impl Read + Seek,
) -> Result<OwnerExportStream, OwnerExportArchiveError> {
    let bytes = unzip_owner_export(source)?;
    OwnerExportStream::parse(&bytes).map_err(|refusal| match refusal {
        OwnerImportRefusal::NoHeader | OwnerImportRefusal::NotARecord { line: 0, .. } => {
            OwnerExportArchiveError::FirstRecord(refusal)
        }
        refusal => OwnerExportArchiveError::InvalidStream(refusal),
    })
}

fn unzip_owner_export(source: impl Read + Seek) -> Result<Vec<u8>, OwnerExportArchiveError> {
    let invalid_zip = |err: zip::result::ZipError| OwnerExportArchiveError::InvalidZip(err.into());
    let mut archive = ZipArchive::new(source).map_err(invalid_zip)?;
    if archive.has_duplicate_names() {
        return Err(OwnerExportArchiveError::DuplicateEntry);
    }
    let index = archive
        .index_for_name_raw(OWNER_EXPORT_ENTRY.as_bytes())
        .ok_or(OwnerExportArchiveError::MissingStream)?;
    let mut stream = archive
        .by_index_with_options(
            index,
            ZipReadOptions::new().enforce_header_consistency(true),
        )
        .map_err(invalid_zip)?;
    if !stream.is_file() {
        return Err(OwnerExportArchiveError::StreamNotAFile);
    }

    let mut bytes = Vec::new();
    stream
        .read_to_end(&mut bytes)
        .map_err(OwnerExportArchiveError::ReadStream)?;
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
        let parsed = parse_owner_export_archive(Cursor::new(archive)).unwrap();
        assert_eq!(parsed.header().owner, owner);
    }

    #[test]
    fn rejects_a_malformed_zip() {
        assert!(matches!(
            parse_owner_export_archive(Cursor::new(b"not a zip")),
            Err(OwnerExportArchiveError::InvalidZip(_))
        ));
    }

    #[test]
    fn requires_the_exact_entry_name() {
        let archive = zip(&[("folder/export.jsonl", b"ignored")]);
        assert!(matches!(
            parse_owner_export_archive(Cursor::new(archive)),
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
            parse_owner_export_archive(Cursor::new(archive)),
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
            parse_owner_export_archive(archive),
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
            parse_owner_export_archive(Cursor::new(archive)),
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
            let error = parse_owner_export_archive(Cursor::new(archive)).unwrap_err();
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
            parse_owner_export_archive(Cursor::new(archive)),
            Err(OwnerExportArchiveError::InvalidStream(
                OwnerImportRefusal::NoTrailer
            ))
        ));
    }
}
