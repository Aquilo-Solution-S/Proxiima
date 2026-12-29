//! How far apart conversation turns are in meaning.

use proxiima_core::embedding::AskedVector;
use proxiima_core::storage_ports::{TurnAmongLines, TurnsApart};
use proxiima_core::{MemoryId, StorageError};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::error::map_err;

/// The distance of every two of `turns` that have vectors in one space of `asked`, the
/// one asked of their owner. A list for each space.
pub(crate) async fn turns_apart_on_connection(
    connection: &mut PgConnection,
    turns: &[TurnAmongLines],
    asked: &[AskedVector],
) -> Result<Vec<Vec<TurnsApart>>, StorageError> {
    let (mut named, mut lines) = (Vec::new(), Vec::new());
    for TurnAmongLines { turn, around } in turns {
        for line in std::iter::once(turn).chain(around) {
            named.push(turn.into_inner());
            lines.push(line.into_inner());
        }
    }
    let (mut owners, mut models, mut dims) = (Vec::new(), Vec::new(), Vec::new());
    for asked in asked {
        let space = asked.vector.space();
        for owner in &asked.owners {
            owners.push(owner.into_inner());
            models.push(space.model_id());
            dims.push(crate::pgvector::Lane::of(space.dim()).width);
        }
    }
    let rows: Vec<DistancesOfOne> = sqlx::query_as(TURNS_APART)
        .bind(&named)
        .bind(&lines)
        .bind(&owners)
        .bind(&models)
        .bind(&dims)
        .fetch_all(connection)
        .await
        .map_err(map_err)?;
    let one_space = rows.chunk_by(|one, two| (&one.0, one.1) == (&two.0, two.1));
    let apart = |(_, _, one, others, distances): &DistancesOfOne| {
        let one = MemoryId::new(*one);
        let others = others.iter().copied().map(MemoryId::new);
        let apart = |(other, &distance)| TurnsApart {
            turns: [one, other],
            distance,
        };
        others.zip(distances).map(apart).collect::<Vec<_>>()
    };
    Ok(one_space
        .map(|rows| rows.iter().flat_map(apart).collect())
        .collect())
}

/// A space of vectors, a turn, and its distances to those with a later id.
type DistancesOfOne = (String, i16, Uuid, Vec<Uuid>, Vec<f64>);

/// `$1` a turn beside each of its lines `$2`, then the space `$4`, `$5` asked of each
/// owner `$3`. A turn stands for the mean of its lines: a short answer says little
/// alone. A long line counts as much as a short one, and a turn whose own words have no
/// vector stands for nothing.
const TURNS_APART: &str = "WITH meant AS (
         SELECT said.turn, h.model_id, h.dim, public.avg(line.vec) AS vec
           FROM (SELECT DISTINCT turn, line FROM unnest($1::uuid[], $2::uuid[])
                     AS said(turn, line)) said
           JOIN proxiima_core.embedding_heads h ON h.entity_id = said.line
           JOIN unnest($3::uuid[], $4::text[], $5::smallint[]) AS asked(owner_id, model_id, dim)
             ON h.owner_id = asked.owner_id AND h.model_id = asked.model_id
            AND h.dim = asked.dim
          CROSS JOIN LATERAL (
                SELECT public.avg(e.vec) AS vec FROM proxiima_core.embeddings e
                 WHERE e.entity_id = h.entity_id AND e.model_id = h.model_id
                   AND e.dim = h.dim AND e.embedding_version = h.embedding_version
          ) line
          WHERE line.vec IS NOT NULL
          GROUP BY said.turn, h.model_id, h.dim
         HAVING bool_or(said.line = said.turn)
     )
     SELECT one.model_id, one.dim, one.turn, array_agg(two.turn),
            array_agg(one.vec OPERATOR(public.<=>) two.vec)
       FROM meant one
       JOIN meant two
         ON one.turn < two.turn AND one.model_id = two.model_id AND one.dim = two.dim
      GROUP BY one.model_id, one.dim, one.turn
      ORDER BY one.model_id, one.dim";
