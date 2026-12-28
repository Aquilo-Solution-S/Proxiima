//! The Goals that hold the words of a question.

use proxiima_core::verbs::goal_write::GoalState;
use proxiima_core::verbs::query::SeriesHead;
use proxiima_core::{OwnerId, StorageError};
use sqlx::PgConnection;

use crate::error::map_err;

/// A Goal is no search row: its words are analyzed here, under the database's
/// own text search configuration, as the question's are. The cost grows with the
/// owners' Goals, about 15 µs for each.
pub(crate) async fn goals_by_words_on_connection(
    connection: &mut PgConnection,
    read_owners: &[OwnerId],
    words: &str,
    limit: u32,
) -> Result<Vec<SeriesHead>, StorageError> {
    let owners: Vec<uuid::Uuid> = read_owners.iter().map(|owner| owner.into_inner()).collect();
    let found: Vec<(uuid::Uuid, uuid::Uuid, GoalState)> = sqlx::query_as(
        "WITH asked AS MATERIALIZED (
             SELECT config,
                    tsvector_to_array(proxiima_core.lexical_tsv(config, $1)) AS words,
                    replace(plainto_tsquery(config, proxiima_core.lexical_scrub($1))::text,
                            ' & ', ' | ')::tsquery AS any_word
               FROM proxiima_core.lexical_config() config
         )
         SELECT g.handle, g.t, g.state
           FROM asked
          CROSS JOIN proxiima_core.goal_head h
           JOIN proxiima_core.goal g ON g.handle = h.handle AND g.t = h.t
          CROSS JOIN LATERAL (
               SELECT proxiima_core.lexical_tsv(asked.config,
                                                concat_ws(' ', g.title, g.text)) AS words
               OFFSET 0) said
          WHERE h.owner_id = ANY($2)
            AND said.words @@ asked.any_word
          ORDER BY (SELECT count(*) FROM unnest(said.words) word
                     WHERE word.lexeme = ANY (asked.words)) DESC,
                   (SELECT count(*)
                      FROM unnest(proxiima_core.lexical_tsv(asked.config, g.title)) word
                     WHERE word.lexeme = ANY (asked.words)) DESC,
                   g.state IN ('Achieved', 'Abandoned'),
                   g.t DESC
          LIMIT $3",
    )
    .bind(words)
    .bind(owners)
    .bind(i64::from(limit))
    .fetch_all(connection)
    .await
    .map_err(map_err)?;
    Ok(found
        .into_iter()
        .map(|(handle, head, state)| SeriesHead {
            handle,
            head,
            state,
        })
        .collect())
}
