//! A Qdrant index under a prefix no other test uses, dropped with its
//! collections and aliases when the test ends, passed or not. The crate's own live
//! tests include this file too.

#![allow(dead_code)]

use proxiima_core::{
    EmbeddableEntityRef, EmbeddingDim, EmbeddingSpace, MemoryId, MemoryKind, SpaceVector,
};
use proxiima_vector_qdrant::{DeploymentMode, QdrantVectorIndex, QdrantVectorIndexConfig};
use qdrant_client::Qdrant;
use qdrant_client::qdrant::value::Kind;
use qdrant_client::qdrant::vectors_output::VectorsOptions;
use qdrant_client::qdrant::{Condition, Filter, ScrollPointsBuilder};
use uuid::Uuid;

/// The Qdrant every live test reaches.
pub fn url() -> String {
    std::env::var("PROXIIMA_TEST_QDRANT_URL")
        .expect("PROXIIMA_TEST_QDRANT_URL names the test Qdrant")
}

/// A client of the test Qdrant, for what a test does behind the index. Its
/// deadline is wide: dropping a collection waits on a server that may be
/// building another test's graph.
pub fn client() -> Qdrant {
    Qdrant::from_url(&url())
        .timeout(std::time::Duration::from_secs(120))
        .skip_compatibility_check()
        .build()
        .expect("Qdrant client")
}

/// Collections under one fresh prefix, deleted on drop.
pub struct Scratch {
    pub prefix: String,
    pub client: Qdrant,
}

/// A chunk point as the index stored it. A reservation holds none of the
/// memory's metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub generation: i64,
    pub published: bool,
    pub owner: Option<String>,
    pub is_head: Option<bool>,
    pub is_memory: Option<bool>,
    /// Whether the point stores a chunk vector, whatever its payload says.
    pub vector: bool,
}

impl Scratch {
    pub fn new() -> Self {
        let prefix = format!("t-{}", &Uuid::new_v4().simple().to_string()[..16]);
        Self {
            prefix,
            client: client(),
        }
    }

    /// The index of store `store_number` under this prefix; each call is
    /// another index, as another process would hold.
    pub fn index(&self, store_number: u16) -> QdrantVectorIndex {
        QdrantVectorIndex::new(&self.config(&[]), store_number).expect("index")
    }

    /// As [`Self::index`], on a peer whose collections an operator makes.
    pub fn pre_provisioned_index(&self, store_number: u16) -> QdrantVectorIndex {
        let config = self
            .config(&[])
            .with_deployment_mode(DeploymentMode::PreProvisioned);
        QdrantVectorIndex::new(&config, store_number).expect("index")
    }

    /// As [`Self::index`], whose every request, and a search's zero band,
    /// ends within `seconds`.
    pub fn index_timing_out(&self, store_number: u16, seconds: &str) -> QdrantVectorIndex {
        let config = self.config(&[("PROXIIMA_QDRANT_TIMEOUT_SECONDS", seconds)]);
        QdrantVectorIndex::new(&config, store_number).expect("index")
    }

    /// The configuration of an index under this prefix, with `more` set.
    fn config(&self, more: &[(&str, &str)]) -> QdrantVectorIndexConfig {
        let url = url();
        let mut pairs = vec![
            ("PROXIIMA_QDRANT_URL", url.as_str()),
            ("PROXIIMA_QDRANT_COLLECTION_PREFIX", self.prefix.as_str()),
        ];
        pairs.extend_from_slice(more);
        QdrantVectorIndexConfig::from_lookup(&proxiima_core::env_from_pairs(&pairs))
            .expect("config")
            .expect("a URL is set")
    }

    /// Every collection under this prefix.
    pub async fn collections(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .client
            .list_collections()
            .await
            .expect("list collections")
            .collections
            .into_iter()
            .map(|collection| collection.name)
            .filter(|name| name.starts_with(&format!("{}_", self.prefix)))
            .collect();
        names.sort();
        names
    }

    /// The one collection under this prefix.
    pub async fn only_collection(&self) -> String {
        let names = self.collections().await;
        assert_eq!(names.len(), 1, "{names:?}");
        names.into_iter().next().expect("one collection")
    }

    pub async fn drop_collection(&self, name: &str) {
        self.client
            .delete_collection(name)
            .await
            .expect("delete collection");
    }

    /// Chunk points of `entity` across this prefix's collections, by
    /// generation.
    pub async fn chunks(&self, entity: Uuid) -> Vec<Chunk> {
        let mut chunks = Vec::new();
        for name in self.collections().await {
            let response = self
                .client
                .scroll(
                    ScrollPointsBuilder::new(&name)
                        .filter(Filter::must([
                            Condition::matches("kind", "chunk".to_owned()),
                            Condition::matches("entity_id", entity.to_string()),
                        ]))
                        .limit(10_000)
                        .with_payload(true)
                        .with_vectors(true),
                )
                .await
                .expect("scroll chunks");
            for point in response.result {
                let field = |key: &str| point.payload.get(key).and_then(|v| v.kind.clone());
                let (Some(Kind::IntegerValue(generation)), Some(Kind::BoolValue(published))) =
                    (field("generation"), field("published"))
                else {
                    panic!("a chunk point without its fields: {point:?}");
                };
                let flag = |key: &str| match field(key) {
                    None => None,
                    Some(Kind::BoolValue(value)) => Some(value),
                    Some(other) => panic!("{key} holds {other:?}"),
                };
                let owner = match field("owner_id") {
                    None => None,
                    Some(Kind::StringValue(owner)) => Some(owner),
                    Some(other) => panic!("owner_id holds {other:?}"),
                };
                let vector = match point.vectors.and_then(|vectors| vectors.vectors_options) {
                    Some(VectorsOptions::Vectors(named)) => named.vectors.contains_key("chunk"),
                    Some(VectorsOptions::Vector(_)) => true,
                    None => false,
                };
                chunks.push(Chunk {
                    generation,
                    published,
                    owner,
                    is_head: flag("is_head"),
                    is_memory: flag("is_memory"),
                    vector,
                });
            }
        }
        chunks.sort_by_key(|chunk| chunk.generation);
        chunks
    }

    /// How many chunk points of `entity` this prefix holds.
    pub async fn chunk_points(&self, entity: Uuid) -> u64 {
        self.chunks(entity).await.len() as u64
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let prefix = format!("{}_", self.prefix);
        // The test's runtime may be gone or blocked here; clean up on our own.
        let cleanup = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("cleanup runtime");
            runtime.block_on(async move {
                let client = client();
                // An alias a test made goes with its collection, and on its
                // own where it outlives it.
                if let Ok(aliases) = client.list_aliases().await {
                    for alias in aliases.aliases {
                        if alias.alias_name.starts_with(&prefix) {
                            let _ = client.delete_alias(alias.alias_name).await;
                        }
                    }
                }
                let Ok(listed) = client.list_collections().await else {
                    return;
                };
                for collection in listed.collections {
                    if collection.name.starts_with(&prefix) {
                        let _ = client.delete_collection(collection.name).await;
                    }
                }
            });
        });
        let _ = cleanup.join();
    }
}

pub fn space(model: &str, dim: EmbeddingDim) -> EmbeddingSpace {
    EmbeddingSpace::new(model, dim)
}

/// A vector of `space` at `angle` radians in its first plane.
pub fn at(space: &EmbeddingSpace, angle: f32) -> SpaceVector {
    let mut values = vec![0.0; space.dim().width()];
    values[0] = angle.cos();
    values[1] = angle.sin();
    SpaceVector::new(space.clone(), values).expect("width")
}

pub fn fact(id: Uuid) -> EmbeddableEntityRef {
    EmbeddableEntityRef::Memory {
        kind: MemoryKind::Fact,
        memory_id: MemoryId::new(id),
    }
}

/// Ids in ascending order, so a test controls `entries` order and ties.
pub fn id(n: u128) -> Uuid {
    Uuid::from_u128(0x0100_0000_0000_0000_0000_0000_0000_0000 + n)
}
