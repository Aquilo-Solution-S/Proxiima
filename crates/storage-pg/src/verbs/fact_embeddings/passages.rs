//! Which passage of a text a question is about.

use std::collections::HashMap;

use proxiima_core::embedding::{AskedVector, NearestPassage};
use proxiima_core::verbs::schema::MemoryEmbedUnit;
use proxiima_core::{EmbeddableEntityRef, OwnerId, StorageError};
use sqlx::PgConnection;
use uuid::Uuid;

use super::text::load_embedding_texts_on_connection;
use crate::error::map_err;

/// The passage of each of `items` nearest to the question among the vectors
/// asked of its owner. Its row policies decide what the caller reads, so the
/// passage of a Goal it may read through a share alone is not among them.
pub(crate) async fn nearest_passages_on_connection(
    connection: &mut PgConnection,
    items: &[(OwnerId, EmbeddableEntityRef)],
    asked: &[AskedVector],
    units: &[MemoryEmbedUnit],
) -> Result<Vec<NearestPassage>, StorageError> {
    let mut owners = Vec::new();
    let mut of = Vec::new();
    let mut models = Vec::with_capacity(asked.len());
    let mut dims = Vec::with_capacity(asked.len());
    let mut vectors = Vec::with_capacity(asked.len());
    for (nr, asked) in (1_i32..).zip(asked) {
        owners.extend(asked.owners.iter().map(|owner| owner.into_inner()));
        of.resize(owners.len(), nr);
        models.push(asked.vector.space().model_id());
        dims.push(crate::pgvector::Lane::of(asked.vector.space().dim()).width);
        vectors.push(crate::pgvector::vector(asked.vector.values())?);
    }
    if items.is_empty() || owners.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<Uuid> = items.iter().map(|(_, entity)| entity.entity_id()).collect();
    let nearest: Vec<(Uuid, i32)> = sqlx::query_as(
        "SELECT DISTINCT ON (e.entity_id) e.entity_id, e.chunk_ordinal
           FROM unnest($2::uuid[], $3::integer[]) AS asked(owner_id, nr)
           JOIN unnest($4::text[], $5::smallint[], $6::public.vector[])
                WITH ORDINALITY AS q(model_id, dim, vec, nr) ON q.nr = asked.nr
           JOIN proxiima_core.embedding_heads h
             ON h.entity_id = ANY($1) AND h.owner_id = asked.owner_id
            AND h.model_id = q.model_id AND h.dim = q.dim
            AND h.passages_version = h.embedding_version
           JOIN proxiima_core.embeddings e
             ON e.entity_id = h.entity_id AND e.model_id = h.model_id
            AND e.dim = h.dim AND e.embedding_version = h.embedding_version
          ORDER BY e.entity_id, e.vec OPERATOR(public.<=>) q.vec, e.chunk_ordinal",
    )
    .bind(&ids)
    .bind(&owners)
    .bind(&of)
    .bind(&models)
    .bind(&dims)
    .bind(&vectors)
    .fetch_all(&mut *connection)
    .await
    .map_err(map_err)?;
    let nearest: HashMap<Uuid, i32> = nearest.into_iter().collect();
    let texts = load_embedding_texts_on_connection(connection, items, &[], units).await?;
    let passage = |((_, entity), text): (&(OwnerId, EmbeddableEntityRef), Option<String>)| {
        let entity = entity.entity_id();
        let ordinal = usize::try_from(*nearest.get(&entity)?).ok()?;
        NearestPassage::of(entity, text?, ordinal)
    };
    Ok(items.iter().zip(texts).filter_map(passage).collect())
}
