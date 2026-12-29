use std::collections::HashMap;

use proxiima_core::verbs::schema::MemoryEmbedUnit;
use proxiima_core::{EmbeddableEntityRef, MemoryId, OwnerId, StorageError};
use sqlx::{Executor, PgConnection, PgPool, Postgres};
use uuid::Uuid;

use crate::error::map_err;
use proxiima_core::{PgIdent, SqlText};

/// Owner-scoped embed text for one memory or Goal version.
///
/// A memory's text comes from the `(table, column)` its schema declares as its
/// [`proxiima_core::spiice::EmbedUnit`]. A schema that declares none, or
/// that is listed in `non_embeddable_schemas`, has nothing to embed. A Goal's
/// is its title and text, of any schema: also of one this host no longer links.
///
/// # Errors
///
/// Returns `StorageError::Internal` for SQL failures.
pub async fn load_embedding_text(
    pool: &PgPool,
    owner: &OwnerId,
    entity: EmbeddableEntityRef,
    non_embeddable_schemas: &[String],
    units: &[MemoryEmbedUnit],
) -> Result<Option<String>, StorageError> {
    let texts =
        load_embedding_texts(pool, &[(*owner, entity)], non_embeddable_schemas, units).await?;
    Ok(texts.into_iter().next().flatten())
}

/// # Errors
/// Returns storage errors from query execution or invalid stored data.
pub async fn load_embedding_text_on_connection(
    connection: &mut PgConnection,
    owner: &OwnerId,
    entity: EmbeddableEntityRef,
    non_embeddable_schemas: &[String],
    units: &[MemoryEmbedUnit],
) -> Result<Option<String>, StorageError> {
    let texts = load_embedding_texts_on_connection(
        connection,
        &[(*owner, entity)],
        non_embeddable_schemas,
        units,
    )
    .await?;
    Ok(texts.into_iter().next().flatten())
}

/// Owner-scoped embed text for many memories and Goal versions, aligned with
/// `items`.
///
/// One read of the Goals' own rows, one `memory` lookup for the other ids, then
/// one sidecar `embed_text` SELECT per distinct `(table, key column, column)` in
/// that set.
///
/// The key column is part of the bucket key rather than assumed: two
/// schemas may share a table and a text column and still be reached through
/// the column their own `Surface` declares, so bucketing on the pair alone
/// would emit one statement for two different keys.
///
/// # Errors
///
/// Returns `StorageError::Internal` for SQL failures.
pub async fn load_embedding_texts(
    pool: &PgPool,
    items: &[(OwnerId, EmbeddableEntityRef)],
    non_embeddable_schemas: &[String],
    units: &[MemoryEmbedUnit],
) -> Result<Vec<Option<String>>, StorageError> {
    let mut tx = pool.begin().await.map_err(map_err)?;
    let result =
        load_embedding_texts_on_connection(tx.as_mut(), items, non_embeddable_schemas, units)
            .await?;
    tx.commit().await.map_err(map_err)?;
    Ok(result)
}

/// # Errors
/// Returns storage errors from query execution or invalid stored data.
pub async fn load_embedding_texts_on_connection(
    pool: &mut PgConnection,
    items: &[(OwnerId, EmbeddableEntityRef)],
    non_embeddable_schemas: &[String],
    units: &[MemoryEmbedUnit],
) -> Result<Vec<Option<String>>, StorageError> {
    let mut out = vec![None; items.len()];
    let mut goals = Vec::new();
    let mut memories = Vec::new();
    for (index, (owner, entity)) in items.iter().enumerate() {
        let place = Place {
            index,
            row: (entity.entity_id(), owner.into_inner()),
        };
        match entity {
            EmbeddableEntityRef::Goal(_) => goals.push(place),
            EmbeddableEntityRef::Memory { .. } => memories.push(place),
        }
    }
    load_goal_texts(&mut *pool, &goals, &mut out).await?;
    load_memory_texts(
        &mut *pool,
        &memories,
        non_embeddable_schemas,
        units,
        &mut out,
    )
    .await?;
    Ok(out)
}

/// Where the text of the version `row`, its id and Owner, stands in the answer.
struct Place {
    index: usize,
    row: (Uuid, Uuid),
}

fn ids(places: &[Place]) -> Vec<Uuid> {
    places.iter().map(|place| place.row.0).collect()
}

async fn load_goal_texts(
    connection: &mut PgConnection,
    goals: &[Place],
    out: &mut [Option<String>],
) -> Result<(), StorageError> {
    if goals.is_empty() {
        return Ok(());
    }
    let rows: Vec<(Uuid, Uuid, Option<String>)> = sqlx::query_as(
        "SELECT t, owner_id, embed_text
           FROM proxiima_core.live_goal
          WHERE t = ANY($1::uuid[])",
    )
    .bind(ids(goals))
    .fetch_all(connection)
    .await
    .map_err(map_err)?;
    let texts: HashMap<(Uuid, Uuid), Option<String>> = rows
        .into_iter()
        .map(|(t, owner_id, text)| ((t, owner_id), text))
        .collect();
    for goal in goals {
        out[goal.index] = texts.get(&goal.row).cloned().flatten();
    }
    Ok(())
}

async fn load_memory_texts(
    connection: &mut PgConnection,
    memories: &[Place],
    non_embeddable_schemas: &[String],
    units: &[MemoryEmbedUnit],
    out: &mut [Option<String>],
) -> Result<(), StorageError> {
    if memories.is_empty() {
        return Ok(());
    }
    let rows: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
        "SELECT t, owner_id, schema_id
           FROM proxiima_core.live_memory
          WHERE t = ANY($1::uuid[])",
    )
    .bind(ids(memories))
    .fetch_all(&mut *connection)
    .await
    .map_err(map_err)?;
    let mut schema_by_key = HashMap::with_capacity(rows.len());
    for (t, owner_id, schema_id) in rows {
        schema_by_key.insert((t, owner_id), schema_id);
    }

    let mut buckets: HashMap<(String, String, String), Vec<(usize, Uuid)>> = HashMap::new();
    for memory in memories {
        let Some(schema_id) = schema_by_key.get(&memory.row) else {
            continue;
        };
        let Some(unit) = resolve_unit(schema_id, non_embeddable_schemas, units) else {
            continue;
        };
        buckets
            .entry((
                unit.sidecar_table.clone(),
                unit.key_column.clone(),
                unit.column.clone(),
            ))
            .or_default()
            .push((memory.index, memory.row.0));
    }

    for ((table, key, column), members) in buckets {
        let table = PgIdent::table(&table)?;
        let key = PgIdent::column(&key)?;
        let column = PgIdent::column(&column)?;
        let member_ids: Vec<Uuid> = members.iter().map(|(_, t)| *t).collect();
        // `c.{key}` is the sidecar's memory column as its `Surface`
        // declares it; the alias back to `t` is this function's own row
        // shape, which stays one spelling whatever a spiice names its
        // column — the same rule the search legs keep.
        let mut sql = SqlText::new("SELECT c.");
        sql.push_ident(&key)
            .push(" AS t, c.")
            .push_ident(&column)
            .push("\n               FROM ")
            .push_ident(&table)
            .push(" c\n              WHERE c.")
            .push_ident(&key)
            .push(" = ANY($1::uuid[])");
        let texts: Vec<(Uuid, Option<String>)> = sqlx::query_as(sql)
            .bind(&member_ids)
            .fetch_all(&mut *connection)
            .await
            .map_err(map_err)?;
        let mut text_by_t = HashMap::with_capacity(texts.len());
        for (t, text) in texts {
            if let Some(text) = text {
                text_by_t.insert(t, text);
            }
        }
        for (index, t) in members {
            if let Some(text) = text_by_t.get(&t) {
                out[index] = Some(text.clone());
            }
        }
    }
    Ok(())
}

/// Owner-scoped read of a Fact row's rendered text on the caller's connection.
///
/// # Errors
///
/// Returns `StorageError::Internal` for SQL failures.
pub async fn load_fact_text_on_connection(
    connection: &mut PgConnection,
    owner: &OwnerId,
    memory_id: MemoryId,
    units: &[MemoryEmbedUnit],
) -> Result<Option<String>, StorageError> {
    let schema_id = fetch_schema_id(&mut *connection, owner, memory_id).await?;
    let Some(unit) = schema_id.and_then(|schema_id| resolve_unit(&schema_id, &[], units)) else {
        return Ok(None);
    };
    fetch_unit_text(connection, memory_id, unit).await
}

/// The unit a memory written under `schema_id` is embedded from.
fn resolve_unit<'a>(
    schema_id: &str,
    non_embeddable_schemas: &[String],
    units: &'a [MemoryEmbedUnit],
) -> Option<&'a MemoryEmbedUnit> {
    if non_embeddable_schemas
        .iter()
        .any(|excluded| excluded == schema_id)
    {
        return None;
    }
    units
        .iter()
        .find(|unit| unit.schema_id.as_str() == schema_id)
}

async fn fetch_schema_id<'e, E>(
    exec: E,
    owner: &OwnerId,
    memory_id: MemoryId,
) -> Result<Option<String>, StorageError>
where
    E: Executor<'e, Database = Postgres>,
{
    sqlx::query_scalar(
        "SELECT m.schema_id
           FROM proxiima_core.live_memory m
          WHERE m.t = $1
            AND m.owner_id = $2",
    )
    .bind(memory_id.into_inner())
    .bind(owner.into_inner())
    .fetch_optional(exec)
    .await
    .map_err(map_err)
}

async fn fetch_unit_text<'e, E>(
    exec: E,
    memory_id: MemoryId,
    unit: &MemoryEmbedUnit,
) -> Result<Option<String>, StorageError>
where
    E: Executor<'e, Database = Postgres>,
{
    let table = PgIdent::table(&unit.sidecar_table)?;
    let key = PgIdent::column(&unit.key_column)?;
    let column = PgIdent::column(&unit.column)?;
    // The filter reads the DECLARED memory-key column, never `t`: the unit
    // carries it off the schema's `Surface` for exactly this statement.
    let mut sql = SqlText::new("SELECT c.");
    sql.push_ident(&column)
        .push("\n           FROM ")
        .push_ident(&table)
        .push(" c\n          WHERE c.")
        .push_ident(&key)
        .push(" = $1");
    sqlx::query_scalar(sql)
        .bind(memory_id.into_inner())
        .fetch_optional(exec)
        .await
        .map_err(map_err)
}
