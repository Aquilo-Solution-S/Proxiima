//! A store's chunk vectors in Qdrant: [`QdrantVectorIndex`] implements
//! [`proxiima_core::storage_ports::VectorIndex`] over Qdrant's gRPC API.
//!
//! A host hands a [`QdrantVectorIndexConfig`] to the facade's
//! `RuntimeBuilder::qdrant_vector_index`, which builds the index for the
//! store number the store's database opens as; the store keeps each
//! entity's head and pays index debt as the port describes. Each embedding
//! space has one collection, laid out in the [`layout`] module.
//!
//! It needs Qdrant 1.20.2 or later, the release its live tests run on: one
//! that honours an upsert's `InsertOnly` and `UpdateOnly` modes and its
//! update filter inside a batch update, which lets writers race without
//! any replacing another's state. The index checks the server's version
//! before its first write and refuses an older one.
//!
//! Each collection keeps one replica, and strict mode off. Every comparison
//! a write makes is Qdrant's inside one update, which holds only where one
//! replica applies every update in one order: replicas that each committed
//! another attempt of one generation could drop each other's chunks. Strict
//! mode refuses requests this index sends, some only after it changed the
//! collection. The index makes its collections that way, with automatic
//! sharding, and before it writes anything into one, `entries`' sweep
//! included, and before it searches one, it refuses one with a replication
//! factor above one, custom sharding, strict mode on, or a shard that is not
//! a single active replica on the server that answered: a shard on another
//! peer, a second local replica, a shard transfer or a resharding under way.
//! Every write asks for strong ordering besides. The deployment this needs:
//! every shard of each of these collections local to the Qdrant peer the
//! index talks to, as one replica, none moved or resharded while the
//! store's writers run. The [`DeploymentMode`] says how they come to be:
//! on a standalone server ([`DeploymentMode::Standalone`], the default) the
//! index makes each on the first write to its space; on a cluster, where
//! Qdrant would spread the shards of a collection it makes across the
//! peers, an operator makes each collection with every shard on the peer
//! the index talks to ([`DeploymentMode::PreProvisioned`]), and the index
//! makes none. The check is a preflight, run once per operation on a space
//! before its first request, not before each request a put sends: a
//! defence, not a lock, so the store's writers stop before an operator
//! changes where a collection's shards are.
//!
//! Every write lands under the port's rules (`Proxiima.Search.putLands`,
//! `Proxiima.Search.deleteRemoves`, `Proxiima.Search.metadataLands`), each
//! comparison made by Qdrant inside the write as a filtered update. Each put
//! runs as an attempt of its own: it keeps the committed publication whole
//! until its own commits, and attaches its vectors only to its own reserved
//! chunks that remain, so a delete or another attempt that removed them
//! leaves no vector behind. It reads its claim back before it attaches, but
//! can lose it after that read and still attach to its own remaining
//! chunks, which stay until `entries` drops them where its writer stopped
//! there; its commit lands only while the key's `active_attempt` is still
//! its own, so an attempt that lost its claim never becomes visible. A
//! claim lands only on the claim sequence
//! the put read, which every claim raises, so a copy of a claim request
//! that Qdrant runs late never takes a key back. A put whose claim another
//! writer took before it committed fails as retryable. Each point update is
//! sent once, never again by the client: a copy Qdrant applied late would
//! run out of turn, so a failed one is unavailable and the store retries it
//! as a new attempt. Each chunk is stored twice in full `f32` on disk:
//! scaled to unit length, found through int8 quantization kept in memory,
//! and as it was put, without a graph or quantization. Of its payload
//! indexes only the owner's, which every search filters on, has graph links
//! of its own and stays in memory, with the bool ones; the other keyword and
//! integer indexes are on disk in each segment Qdrant has optimized (one
//! that still takes writes holds its indexes in memory). A search admits
//! each memory by its key's committed state and scores it exactly against
//! every chunk of that publication as it was put, all of them read, each
//! cosine summed in `f64` as the reference index sums it.
//! Which memories the graph's shortlist finds is approximate;
//! their scores, order and the window's cutoff among them are exact, the
//! shortlist read on past every short answer and past memories the graph
//! ties at a full answer's weakest score, up to a cap past which the
//! search fails as unavailable, and
//! where fewer than the window score above zero among them, every memory
//! the filter admits is scored exactly. Every request is held under a byte
//! budget, and an entry that cannot fit one is refused before the store
//! stages any debt for it.
//!
//! `entries` drops the chunks of put attempts another put displaced or a
//! fence reached, a bounded number per call. It lists a key only while
//! every chunk of its committed publication is there, and withdraws one
//! short of a chunk from the key's state, fencing the key at that
//! generation and keeping its claim: no put of that generation or an older
//! one lands, and the store's sweep has the key embedded again at a newer
//! one. The chunks of an attempt that
//! still holds its key's claim stay, as it may yet commit: a writer that
//! stopped for good while holding it leaves them until another put of the
//! key takes the claim or a delete fences it, which a store sends as it
//! pays the failed put's index debt.
//!
//! Generations, fences and revisions are at most 2^53: Qdrant compares
//! integers in ranges as doubles, which are exact up to there. A model id is
//! at most 1024 bytes: every key's state stores it, and a page of states
//! stays inside the reply the index decodes. Every point reply is decoded
//! up to 8 MiB and refused past it as unavailable, so a collection holding
//! points larger than the index writes never fills the host's memory.
//!
//! The collections under a store's `{prefix}_s{store}_` names belong to its
//! index alone, and each is a collection of its own: Qdrant resolves an
//! alias in every request but its listing of collections, so a name that is
//! an alias, of another store's collection or any other, is refused before
//! any read or write through it. Every write reads its collection's shape first and refuses
//! one made another way, but that read is a defence, not a lock: an
//! operator who drops a collection and makes it again under the same name
//! stops every writer of the store first.

// The live tests share their scratch helpers with the integration tests,
// which name this crate.
#[cfg(test)]
extern crate self as proxiima_vector_qdrant;

mod config;
mod cosine;
mod error;
mod index;
pub mod layout;
mod locks;
mod points;
mod replies;
mod schema;
pub mod settings;

pub use config::{DeploymentMode, QdrantVectorIndexConfig};
pub use error::QdrantConfigError;
pub use index::QdrantVectorIndex;
pub use layout::CollectionPrefix;
