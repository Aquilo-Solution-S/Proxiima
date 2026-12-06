use std::io::{self, Read, Seek};

use zip::{ZipArchive, read::ZipReadOptions};

use crate::OwnerExportRecord;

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
    #[error("{OWNER_EXPORT_ENTRY} must start with an engine export header")]
    FirstRecord,
    #[error(transparent)]
    InvalidStream(#[from] proxiima_core::OwnerImportRefusal),
}

/// Read the engine JSON Lines stream from an owner export ZIP.
///
/// Only the declared engine entry is opened. Other entries, including
/// descriptive metadata, are ignored. The stream is buffered in memory.
/// Pass the bytes to [`crate::Engine::import_owner`] for full validation and
/// transactional import.
///
/// # Errors
///
/// Returns [`OwnerExportArchiveError`] for an invalid ZIP, duplicate entry
/// names, an absent or unreadable engine entry, or a missing engine header.
pub fn read_owner_export_archive(
    source: impl Read + Seek,
) -> Result<Vec<u8>, OwnerExportArchiveError> {
    let bytes = unzip_owner_export(source)?;
    let first_line = bytes
        .split(|&byte| byte == b'\n')
        .next()
        .unwrap_or_default();
    if !matches!(
        serde_json::from_slice(first_line),
        Ok(OwnerExportRecord::Header(_))
    ) {
        return Err(OwnerExportArchiveError::FirstRecord);
    }
    Ok(bytes)
}

/// Extract the declared stream from a ZIP and parse it once before inspecting
/// its header or passing it to the engine's import transaction.
///
/// # Errors
///
/// Returns an archive error for an invalid ZIP or a refusal for an invalid stream.
pub fn parse_owner_export_archive(
    source: impl Read + Seek,
) -> Result<proxiima_core::owner_inverse::OwnerExportStream, OwnerExportArchiveError> {
    let bytes = unzip_owner_export(source)?;
    Ok(proxiima_core::owner_inverse::OwnerExportStream::parse(
        &bytes,
    )?)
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
    use std::io::{Cursor, Write};

    use super::*;
    use crate::{OwnerExportHeader, OwnerExportTarget, OwnerId, UserId};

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

    #[test]
    fn reads_only_the_exact_engine_entry_in_a_deflated_zip64() {
        let person = UserId::new(uuid::Uuid::now_v7());
        let target = OwnerExportTarget::PersonalOwner { user_id: person };
        let stream = OwnerExportRecord::Header(OwnerExportHeader {
            operation_id: uuid::Uuid::now_v7(),
            target,
            owner: OwnerId::from(person),
            store_number: 0,
            derived_requester: None,
            derived_auth_path: "system".to_owned(),
            exported_at: time::OffsetDateTime::UNIX_EPOCH,
        })
        .to_jsonl_line()
        .unwrap();
        let archive = zip(&[
            ("home.json", b"ignored"),
            ("../export.jsonl", b"ignored"),
            (OWNER_EXPORT_ENTRY, &stream),
        ]);
        assert_eq!(
            read_owner_export_archive(Cursor::new(archive)).unwrap(),
            stream
        );
    }

    #[test]
    fn rejects_a_malformed_zip() {
        assert!(matches!(
            read_owner_export_archive(Cursor::new(b"not a zip")),
            Err(OwnerExportArchiveError::InvalidZip(_))
        ));
    }

    #[test]
    fn requires_the_exact_entry_name() {
        let archive = zip(&[("folder/export.jsonl", b"ignored")]);
        assert!(matches!(
            read_owner_export_archive(Cursor::new(archive)),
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
            read_owner_export_archive(Cursor::new(archive)),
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
            read_owner_export_archive(archive),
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
            read_owner_export_archive(Cursor::new(archive)),
            Err(OwnerExportArchiveError::ReadStream(_))
        ));
    }

    #[test]
    fn rejects_metadata_as_the_first_record() {
        let archive = zip(&[(OWNER_EXPORT_ENTRY, b"{\"record\":\"home\"}\n")]);
        assert!(matches!(
            read_owner_export_archive(Cursor::new(archive)),
            Err(OwnerExportArchiveError::FirstRecord)
        ));
    }
}
