//! `core/upload-v1` — the Fact that a file entered the corpus.
//!
//! The upload lane stored the artefact and stopped there: a
//! `core/uploaded-blob-v1` cited object, content-addressed by BLAKE3, and
//! its id handed back. What nothing wrote was a record that the upload
//! HAPPENED. A cited object is a thing that can be cited; it is not an
//! event, it carries no receipt, it appears in no change history, and
//! nothing in the substrate says who put it there or when. Spiices filled
//! that in themselves, which made "a file entered the corpus" a per-spiice
//! guarantee — true in the spiices that bothered, absent everywhere else.
//!
//! This schema makes it a substrate guarantee. The Fact cites the artefact
//! through `memory.blob_id`, so the event and the bytes are one
//! hop apart in both directions — and, since the citation is what persists
//! the artefact, they are written together or not at all
//! ([`crate::engine::UploadCompleted`]).

use crate::{
    DurablePayloadBuilder, FactPayload, KeyField, PayloadDisplay, PayloadKeyBuilder,
    PayloadProjection,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// One file's arrival, as the store recorded it.
///
/// Every field here is a copy of what the completed upload reported, and
/// the upload reports what it STORED — on a replay of the same bytes under
/// a different name, that is the first upload's filename, not the second
/// caller's. The Fact therefore describes the artefact in the corpus, which
/// is the thing a reader can go and fetch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UploadV1 {
    /// Filename under which the artefact is held, as reported by the store.
    pub filename: String,
    /// MIME type declared at prepare time.
    pub mime: String,
    /// Exact byte length of the stored artefact.
    pub byte_len: u64,
    /// Lowercase-hex BLAKE3 of the bytes: the artefact's identity, the
    /// upload lane's dedup key, and this Fact's replay key all at once.
    pub content_hash: String,
}

impl UploadV1 {
    /// The text-search configuration the file name is indexed under. A
    /// filename is not prose: `simple` keeps its words as typed, where a
    /// stemmer would turn "christmas" into "christma" and miss the file the
    /// person named. The upload write stamps it on the search row.
    pub const LEXICAL_LANGUAGE: &'static str = "simple";
}

impl FactPayload for UploadV1 {
    const SCHEMA_ID: &'static str = "core/upload-v1";
    const SCHEMA_VERSION: u32 = 1;

    fn receipt_key(&self) -> Vec<u8> {
        let mut key = PayloadKeyBuilder::new(Self::SCHEMA_ID, Self::SCHEMA_VERSION);
        key.field_str(
            crate::ledger!(Proxiima.Citations.uploadReceiptField),
            &self.content_hash,
        );
        key.finish()
    }

    fn render(&self) -> String {
        format!(
            "uploaded {}\n{}, {} bytes",
            self.filename, self.mime, self.byte_len
        )
    }

    fn sidecar_table() -> Option<&'static str> {
        Some("proxiima_core.upload_v1")
    }
}

impl PayloadProjection for UploadV1 {
    const KEY_FIELDS: &'static [KeyField<Self>] = &[];
    fn display(&self) -> PayloadDisplay {
        PayloadDisplay {
            title: Some(crate::cut_title(&format!("uploaded {}", self.filename))),
            body: Some(self.render()),
            sketch: Some(self.render()),
            ..PayloadDisplay::default()
        }
    }
    fn durable(&self) -> Result<crate::DurablePayload, String> {
        let mut fields = DurablePayloadBuilder::new();
        fields
            .field("filename", &self.filename)?
            .field("mime", &self.mime)?
            .field("byte_len", &self.byte_len)?
            .field("content_hash", &self.content_hash)?;
        Ok(fields.finish())
    }
}

#[cfg(test)]
mod projection_tests {
    use super::*;

    fn upload(filename: String) -> UploadV1 {
        UploadV1 {
            filename,
            mime: "text/plain".into(),
            byte_len: 3,
            content_hash: "hash".into(),
        }
    }

    #[test]
    fn title_names_the_file_and_is_cut_to_the_title_limit() {
        assert_eq!(
            upload("christmas-pre-order-sheet.txt".into())
                .display()
                .title,
            Some("uploaded christmas-pre-order-sheet.txt".into())
        );
        let max = crate::ledger!(Proxiima.Memory.titleMax);
        let long = upload("é".repeat(max)).display().title.expect("title");
        assert_eq!(long.chars().count(), max);
        assert!(long.starts_with("uploaded éé"));
    }
    #[test]
    fn durable_matches_current_wire_encoding() {
        let value = UploadV1 {
            filename: "file.txt".into(),
            mime: "text/plain".into(),
            byte_len: 3,
            content_hash: "hash".into(),
        };
        assert_eq!(
            value.durable().expect("durable").canonical_bytes(),
            crate::canonical_json_bytes(&serde_json::to_value(&value).expect("wire"))
        );
    }
}
