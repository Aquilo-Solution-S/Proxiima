use std::collections::HashMap;

use proxiima_core::StorageError;
use proxiima_core::verbs::schema::PayloadKind;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use super::{MigrationInput, MigrationPlan, PgSchemaEvolution, refused};
use crate::error::map_err;

// `Proxiima.SchemaEvolution.rebuildParts`.
pub(super) async fn rebuild(
    tx: &mut Transaction<'_, Postgres>,
    input: &MigrationInput,
    plan: &MigrationPlan,
    program: &PgSchemaEvolution,
) -> Result<(), StorageError> {
    let sources: Vec<_> = input
        .memories
        .iter()
        .map(|m| m.id().into_inner())
        .chain(input.goals.iter().map(|g| g.id().into_inner()))
        .collect();
    // A source's spaces are those it has a head or job in, less the Owner's
    // retired spaces: a `processing` claim a purge kept settles in its
    // retired space, and its successor is queued in no such space.
    let spaces: Vec<(Uuid, String, i16)> = sqlx::query_as(
        "WITH retired AS (
             SELECT o.model_id, o.dim
               FROM proxiima_core.embedding_route_revisions r
              CROSS JOIN LATERAL unnest(r.retired_model_ids, r.retired_dims) AS o(model_id, dim)
              WHERE r.owner_id = $2)
         SELECT s.entity_id, s.model_id, s.dim
           FROM (SELECT entity_id,model_id,dim FROM proxiima_core.embedding_heads WHERE entity_id=ANY($1::uuid[]) AND owner_id=$2
                 UNION SELECT entity_id,model_id,dim FROM proxiima_core.embedding_jobs WHERE entity_id=ANY($1::uuid[]) AND owner_id=$2) s
          WHERE NOT EXISTS (SELECT 1 FROM retired r WHERE r.model_id = s.model_id AND r.dim = s.dim)")
        .bind(&sources).bind(input.owner.into_inner()).fetch_all(&mut **tx).await.map_err(map_err)?;
    let mut target_spaces = HashMap::<Uuid, Vec<proxiima_core::embedding::EmbeddingSpace>>::new();
    for (source, model, dim) in spaces {
        let space = crate::pgvector::stored_space(model, dim)?;
        for target in plan.mappings[&source].targets() {
            target_spaces.entry(target).or_default().push(space.clone());
        }
    }
    sqlx::query(
        "DELETE FROM proxiima_core.embedding_jobs WHERE entity_id=ANY($1::uuid[]) AND owner_id=$2",
    )
    .bind(&sources)
    .bind(input.owner.into_inner())
    .execute(&mut **tx)
    .await
    .map_err(map_err)?;
    sqlx::query(
        "DELETE FROM proxiima_core.embedding_heads WHERE entity_id=ANY($1::uuid[]) AND owner_id=$2",
    )
    .bind(&sources)
    .bind(input.owner.into_inner())
    .execute(&mut **tx)
    .await
    .map_err(map_err)?;
    sqlx::query(
        "DELETE FROM proxiima_core.embeddings WHERE entity_id=ANY($1::uuid[]) AND owner_id=$2",
    )
    .bind(&sources)
    .bind(input.owner.into_inner())
    .execute(&mut **tx)
    .await
    .map_err(map_err)?;
    for (target, spaces) in target_spaces {
        let schema = plan
            .memories
            .iter()
            .find(|m| m.id == target)
            .map(|m| (m.payload.kind, &m.payload.schema_id))
            .or_else(|| {
                plan.goals
                    .iter()
                    .find(|g| g.id == target)
                    .map(|g| (PayloadKind::Goal, &g.payload.schema_id))
            });
        let embeddable = schema.is_some_and(|(kind, schema_id)| {
            program.declaration.targets.iter().any(|schema| {
                schema.kind == kind
                    && schema.schema_id() == *schema_id
                    && (kind == PayloadKind::Goal || !schema.embed_units().is_empty())
            })
        });
        if !embeddable {
            continue;
        }
        if plan
            .memories
            .iter()
            .any(|m| m.id == target && m.source.row.forgotten_at.is_some())
            || plan
                .goals
                .iter()
                .any(|g| g.id == target && g.source.forgotten_at.is_some())
        {
            continue;
        }
        crate::verbs::fact_embeddings::enqueue_embedding_jobs_in_tx(
            tx,
            input.owner.into_inner(),
            &[target],
            &spaces,
        )
        .await?;
    }
    refuse_unread_remote_pins(tx, input, plan).await
}

/// `Proxiima.Goals.changeFactRead`: another store's pin is admitted only as a
/// read of it at its source, which a migration cannot make. The original row,
/// rewritten in place, keeps the pins it holds; a new admission of a source
/// that pins another store's memory is refused.
async fn refuse_unread_remote_pins(
    tx: &mut Transaction<'_, Postgres>,
    input: &MigrationInput,
    plan: &MigrationPlan,
) -> Result<(), StorageError> {
    for source in &input.memories {
        let source_id = source.id().into_inner();
        if plan.mappings[&source_id]
            .targets()
            .all(|target| target == source_id)
        {
            continue;
        }
        let pins_another_store: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM proxiima_core.memory_external_origin WHERE t=$1)",
        )
        .bind(source_id)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_err)?;
        if pins_another_store {
            return Err(refused(format!(
                "{source_id} pins a memory of another store; a migration keeps it only on the original row"
            )));
        }
    }
    Ok(())
}
