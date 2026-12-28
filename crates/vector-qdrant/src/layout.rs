//! Where a store's vectors live in Qdrant: collection names, point ids and
//! payload fields.
//!
//! Each embedding space of a store has one collection,
//! `{prefix}_s{store}_d{width}_{model}`, where `{model}` is 128 bits of
//! BLAKE3 over the model id in hex. It holds two kinds of point, told apart
//! by the payload field `kind`:
//!
//! - one **state** point per key, whose id is the entity id and whose set of
//!   named vectors is empty, so it never enters the vector graph. It holds
//!   the key's committed publication (`present`, `generation`, the
//!   `committed_attempt` that wrote it and the metadata), apart from the put
//!   attempt that holds the key's claim (`active_attempt`, empty when none),
//!   the number of claims ever taken on the key (`claim_seq`, which only
//!   grows, so a claim lands only on the state it was read from), and the
//!   delete fence: a fence outlives the chunks it removed, a Goal is
//!   listed without a vector, and `entries` pages the state points in id
//!   order. A committed key also stores the model id, which `entries` checks
//!   against the collection name, how many chunks its publication has
//!   (`chunk_count`), and `metadata_sync_pending` says whether
//!   an owner or head update has reached the state but maybe not yet its
//!   chunks. A key without a committed publication holds none of its
//!   metadata or revisions: a delete drops them with the publication.
//!   `is_memory` tells a memory from a Goal, a memory's publication records its
//!   `memory_kind`, and either records its `schema_id` when the put names one.
//!   Older points without the last two stay eligible until re-embedded
//!   (`Proxiima.Search.vectorSchemaEligible`).
//! - one **chunk** point per chunk of a put attempt, with two named vectors,
//!   the attempt's id (`attempt_id`) and the fields `nearest` filters on:
//!   `chunk`, the components scaled to unit length in cosine, int8 in
//!   memory for the graph, and `raw`, the components as they were put, on
//!   disk without a graph or quantization, which a search scores exactly.
//!   A chunk holding its vector carries its memory's `memory_kind` and
//!   `schema_id` as its key's state does.
//!   A chunk is reserved without a vector (`has_vector` false)
//!   or any of the memory's metadata, gets both once its attempt read the
//!   key's claim back as its own, and is published once it has them. The
//!   attempt can lose the claim after that read and still fill its chunks;
//!   only the attempt that still holds the claim commits, and a search
//!   ranks a key by the chunks of its committed attempt only.
//!
//! A key's state and chunks live and die with one collection: dropping it
//! loses fences and vectors together, and the store's sweep embeds the
//! heads again.

use proxiima_core::{EmbeddingDim, EmbeddingSpace, MemoryKind, StorageError};
use uuid::Uuid;

use crate::QdrantConfigError;

pub(crate) const KIND: &str = "kind";
pub(crate) const ENTITY_ID: &str = "entity_id";
pub(crate) const OWNER_ID: &str = "owner_id";
pub(crate) const IS_HEAD: &str = "is_head";
pub(crate) const IS_MEMORY: &str = "is_memory";
pub(crate) const GENERATION: &str = "generation";
pub(crate) const OWNER_REVISION: &str = "owner_revision";
pub(crate) const HEAD_REVISION: &str = "head_revision";
pub(crate) const VERSION: &str = "version";
pub(crate) const PRESENT: &str = "present";
pub(crate) const PUBLISHED: &str = "published";
pub(crate) const DELETE_FENCE: &str = "delete_fence";
pub(crate) const ATTEMPT_ID: &str = "attempt_id";
pub(crate) const ACTIVE_ATTEMPT: &str = "active_attempt";
pub(crate) const COMMITTED_ATTEMPT: &str = "committed_attempt";
pub(crate) const CLAIM_SEQ: &str = "claim_seq";
pub(crate) const HAS_VECTOR: &str = "has_vector";
pub(crate) const METADATA_SYNC_PENDING: &str = "metadata_sync_pending";
pub(crate) const MODEL_ID: &str = "model_id";
pub(crate) const DIM: &str = "dim";
pub(crate) const CHUNK_COUNT: &str = "chunk_count";
pub(crate) const MEMORY_KIND: &str = "memory_kind";
pub(crate) const SCHEMA_ID: &str = "schema_id";

/// The memory kind as stored in the point payload.
pub(crate) const fn memory_kind_text(kind: MemoryKind) -> &'static str {
    kind.entity_kind().as_str()
}

/// Decode the exact spelling written by [`memory_kind_text`].
pub(crate) fn parse_memory_kind(text: &str) -> Option<MemoryKind> {
    MemoryKind::ALL
        .into_iter()
        .find(|&kind| memory_kind_text(kind) == text)
}

/// The value of [`KIND`] on a state point.
pub(crate) const STATE_KIND: &str = "state";
/// The value of [`KIND`] on a chunk point.
pub(crate) const CHUNK_KIND: &str = "chunk";
/// The name of a chunk point's vector the graph searches: its components
/// scaled to unit length.
pub(crate) const CHUNK_VECTOR: &str = "chunk";
/// The name of a chunk point's vector a search scores: its components as
/// they were put.
pub(crate) const RAW_VECTOR: &str = "raw";

const PREFIX_MAX_CHARS: usize = 64;
const MODEL_HASH_BYTES: usize = 16;

/// The first part of every collection name: 1 to 64 of `[A-Za-z0-9-]`.
///
/// The underscore separates the parts of a name, so a prefix never holds
/// one and one store's collections are never another prefix's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionPrefix(String);

impl CollectionPrefix {
    /// `prefix`, when it is 1 to 64 of `[A-Za-z0-9-]`.
    ///
    /// # Errors
    ///
    /// [`QdrantConfigError`] naming the rule `prefix` breaks, never the
    /// prefix itself.
    pub fn new(prefix: impl Into<String>) -> Result<Self, QdrantConfigError> {
        let prefix = prefix.into();
        if prefix.is_empty()
            || prefix.len() > PREFIX_MAX_CHARS
            || !prefix
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return Err(QdrantConfigError(format!(
                "a collection prefix must be 1 to {PREFIX_MAX_CHARS} of [A-Za-z0-9-]"
            )));
        }
        Ok(Self(prefix))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The collection of one store's embedding space.
pub(crate) fn space_collection(
    prefix: &CollectionPrefix,
    store_number: u16,
    space: &EmbeddingSpace,
) -> String {
    format!(
        "{}{}_{}",
        store_prefix(prefix, store_number),
        space.dim().width(),
        model_hash(space.model_id())
    )
}

/// What every collection name of the store starts with, up to the width.
pub(crate) fn store_prefix(prefix: &CollectionPrefix, store_number: u16) -> String {
    format!("{}_s{store_number}_d", prefix.as_str())
}

/// The width of a space collection of the store named `name`, or `None` for
/// any other collection: one whose name [`space_collection`] would not spell
/// so, with its store number, width and model hash written as it writes them.
pub(crate) fn collection_dim(store_prefix: &str, name: &str) -> Option<EmbeddingDim> {
    let rest = name.strip_prefix(store_prefix)?;
    let (width, hash) = rest.split_once('_')?;
    if hash.len() != 2 * MODEL_HASH_BYTES
        || !hash
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    let dim = EmbeddingDim::from_width(width.parse().ok()?)?;
    (dim.width().to_string() == width).then_some(dim)
}

fn model_hash(model_id: &str) -> String {
    use std::fmt::Write;

    blake3::hash(model_id.as_bytes()).as_bytes()[..MODEL_HASH_BYTES]
        .iter()
        .fold(
            String::with_capacity(2 * MODEL_HASH_BYTES),
            |mut hex, byte| {
                let _ = write!(hex, "{byte:02x}");
                hex
            },
        )
}

/// Namespace of chunk point ids.
const CHUNK_NAMESPACE: Uuid = Uuid::from_u128(0x6b1f_3c2e_9a41_4d8b_b0e5_2f7a_c913_5d60);

/// The id of chunk `ordinal` of `entity`'s publication `generation` as put
/// `attempt` writes it. Every attempt is new, so two attempts, of one
/// generation or of two, write other points and never touch each other's.
pub(crate) fn chunk_point_id(
    entity: Uuid,
    generation: Stamp,
    attempt: Uuid,
    ordinal: usize,
) -> Uuid {
    let mut name = [0_u8; 48];
    name[..16].copy_from_slice(entity.as_bytes());
    name[16..24].copy_from_slice(&generation.get().to_be_bytes());
    name[24..40].copy_from_slice(attempt.as_bytes());
    name[40..].copy_from_slice(&(ordinal as u64).to_be_bytes());
    Uuid::new_v5(&CHUNK_NAMESPACE, &name)
}

/// The largest generation, fence or revision Qdrant compares exactly: its
/// range conditions take doubles, which hold every integer up to 2^53.
pub(crate) const STAMP_MAX: i64 = 1 << 53;

/// A positive generation, fence or revision no larger than [`STAMP_MAX`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Stamp(i64);

impl Stamp {
    /// `value` as the `what` of a call, refused when not positive or past
    /// [`STAMP_MAX`].
    pub(crate) fn new(value: i64, what: &str) -> Result<Self, StorageError> {
        if value <= 0 {
            return Err(StorageError::ConstraintViolation(format!(
                "{what} must be positive"
            )));
        }
        if value > STAMP_MAX {
            return Err(StorageError::ConstraintViolation(format!(
                "{what} must be at most 2^53 for the Qdrant index"
            )));
        }
        Ok(Self(value))
    }

    pub(crate) const fn get(self) -> i64 {
        self.0
    }

    /// The exact double of the stamp, for a range condition.
    #[allow(clippy::cast_precision_loss)]
    pub(crate) const fn bound(self) -> f64 {
        self.0 as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_prefix_is_short_and_holds_no_separator() {
        assert!(CollectionPrefix::new("proxiima").is_ok());
        assert!(CollectionPrefix::new("tenant-7").is_ok());
        assert!(CollectionPrefix::new("x".repeat(64)).is_ok());
        for bad in ["", "a_b", "a b", "ä", "a.b", &"x".repeat(65)] {
            assert!(CollectionPrefix::new(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_space_names_one_collection_the_store_lists_back() {
        let prefix = CollectionPrefix::new("p").unwrap();
        let space = EmbeddingSpace::new("text-embedding-3-large", EmbeddingDim::D3072);
        let collection = space_collection(&prefix, 7, &space);
        assert!(collection.starts_with("p_s7_d3072_"));
        assert_eq!(collection.len(), "p_s7_d3072_".len() + 32);
        let widest = space_collection(
            &CollectionPrefix::new("x".repeat(64)).unwrap(),
            u16::MAX,
            &space,
        );
        assert!(widest.len() < 255, "Qdrant's name limit");

        let store = store_prefix(&prefix, 7);
        assert_eq!(
            collection_dim(&store, &collection),
            Some(EmbeddingDim::D3072)
        );
        for other in [
            format!("{collection}_state"),
            space_collection(&prefix, 70, &space),
            space_collection(&CollectionPrefix::new("p-s7").unwrap(), 7, &space),
            "p_s7_d3071_00000000000000000000000000000000".into(),
            "p_s7_d3072_0000000000000000000000000000000".into(),
            "p_s7_d3072_0000000000000000000000000000000G".into(),
        ] {
            assert_eq!(collection_dim(&store, &other), None, "{other}");
        }
    }

    /// Only a name the store would make is its own: `entries` sweeps every
    /// collection it lists, so another spelling of a width, a store number
    /// or a model hash is someone else's.
    #[test]
    fn a_collection_is_the_stores_only_in_the_spelling_it_makes() {
        let prefix = CollectionPrefix::new("p").unwrap();
        let space = EmbeddingSpace::new("m", EmbeddingDim::D384);
        let made = space_collection(&prefix, 7, &space);
        let hash = made.rsplit('_').next().unwrap();
        let store = store_prefix(&prefix, 7);
        assert_eq!(collection_dim(&store, &made), Some(EmbeddingDim::D384));
        for other in [
            format!("p_s7_d0384_{hash}"),
            format!("p_s7_d+384_{hash}"),
            format!("p_s7_d384.0_{hash}"),
            format!("p_s07_d384_{hash}"),
            format!("p_s+7_d384_{hash}"),
            format!("p_s7_d384_{}", hash.to_uppercase()),
            format!("p_s7_d384_+{}", &hash[1..]),
        ] {
            assert_eq!(collection_dim(&store, &other), None, "{other}");
        }
    }

    #[test]
    fn a_model_id_names_its_own_collection() {
        let prefix = CollectionPrefix::new("p").unwrap();
        let named = |model, width| space_collection(&prefix, 1, &EmbeddingSpace::new(model, width));
        let a = named("a", EmbeddingDim::D384);
        assert_ne!(a, named("b", EmbeddingDim::D384));
        assert_ne!(a, named("a", EmbeddingDim::D768));
        assert_eq!(a, named("a", EmbeddingDim::D384));
    }

    #[test]
    fn chunk_ids_differ_by_entity_generation_attempt_and_ordinal() {
        let entity = Uuid::from_u128(1);
        let attempt = Uuid::from_u128(7);
        let g = |value| Stamp::new(value, "generation").unwrap();
        let id = chunk_point_id(entity, g(5), attempt, 0);
        assert_eq!(id, chunk_point_id(entity, g(5), attempt, 0));
        assert_ne!(id, chunk_point_id(entity, g(6), attempt, 0));
        assert_ne!(id, chunk_point_id(entity, g(5), Uuid::from_u128(8), 0));
        assert_ne!(id, chunk_point_id(entity, g(5), attempt, 1));
        assert_ne!(id, chunk_point_id(Uuid::from_u128(2), g(5), attempt, 0));
    }

    #[test]
    fn a_memory_kind_reads_back_as_it_is_stored() {
        for kind in MemoryKind::ALL {
            assert_eq!(parse_memory_kind(memory_kind_text(kind)), Some(kind));
        }
        for other in ["", "Goal", "fact", "Fact "] {
            assert_eq!(parse_memory_kind(other), None, "{other:?}");
        }
    }

    #[test]
    fn a_stamp_is_positive_and_exact_as_a_double() {
        assert!(Stamp::new(1, "fence").is_ok());
        assert_eq!(
            Stamp::new(STAMP_MAX, "fence").unwrap().bound(),
            9_007_199_254_740_992.0
        );
        for bad in [0, -1, STAMP_MAX + 1, i64::MAX, i64::MIN] {
            assert!(
                matches!(
                    Stamp::new(bad, "delete fence"),
                    Err(StorageError::ConstraintViolation(_))
                ),
                "{bad}"
            );
        }
        let Err(StorageError::ConstraintViolation(text)) = Stamp::new(0, "delete fence") else {
            unreachable!()
        };
        assert_eq!(text, "delete fence must be positive");
    }
}
