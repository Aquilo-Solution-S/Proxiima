//! What a Goal said before its words were changed.

use proxiima_core::verbs::query::EarlierGoalWords;
use proxiima_core::{GoalId, StorageError};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::error::map_err;

/// For each of `goals`, the title and text of the newest version before it that
/// says something else; a text that is not known says nothing. One series has
/// few versions, so each is read from its newest end until the words differ.
pub(crate) async fn earlier_goal_words_on_connection(
    connection: &mut PgConnection,
    goals: &[GoalId],
) -> Result<Vec<EarlierGoalWords>, StorageError> {
    let goals: Vec<Uuid> = goals.iter().map(|goal| goal.into_inner()).collect();
    let rows: Vec<(Uuid, String, Option<String>)> = sqlx::query_as(
        "SELECT g.t, before.title, before.text
           FROM proxiima_core.goal g
          CROSS JOIN LATERAL (
            SELECT v.title, v.text
              FROM proxiima_core.goal v
             WHERE v.handle = g.handle AND v.t < g.t
               AND (v.title <> g.title OR v.text <> g.text)
             ORDER BY v.t DESC
             LIMIT 1) before
          WHERE g.t = ANY($1)",
    )
    .bind(goals)
    .fetch_all(connection)
    .await
    .map_err(map_err)?;
    let words = rows.into_iter();
    Ok(words
        .map(|(goal, title, text)| EarlierGoalWords {
            goal: GoalId::new(goal),
            title,
            text,
        })
        .collect())
}
