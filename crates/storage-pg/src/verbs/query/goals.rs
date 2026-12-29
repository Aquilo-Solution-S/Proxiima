use proxiima_core::verbs::goal_write::GoalState;
use proxiima_core::verbs::query::{
    GoalMotivationFilter, GoalRow, IdStream, QueryCursor, QueryRequest, SupersessionStatus,
};
use proxiima_core::{SqlText, StorageError};
use sqlx::PgConnection;

use crate::error::map_err;

use super::page_fetch_limit;
use super::rows::{GoalRowDb, goal_row_from_db};

pub(super) async fn query_goals_on_connection(
    connection: &mut PgConnection,
    req: &QueryRequest,
    owner_ids: &[uuid::Uuid],
) -> Result<(Vec<GoalRow>, Option<QueryCursor>), StorageError> {
    if !req.answers_stream(IdStream::Goal) {
        return Ok((Vec::new(), None));
    }
    let visible_motivations = match &req.motivated_by {
        GoalMotivationFilter::MotivatedBy(ids) => {
            let candidates = ids.iter().map(|id| id.into_inner()).collect::<Vec<_>>();
            Some(load_visible_perspective_ids(connection, owner_ids, &candidates).await?)
        }
        GoalMotivationFilter::Any | GoalMotivationFilter::Unmotivated => None,
    };
    if visible_motivations.as_ref().is_some_and(Vec::is_empty) {
        return Ok((Vec::new(), None));
    }
    let filters = goal_filters(req, visible_motivations.as_deref());
    let sql = goal_page_sql(req, &filters);
    let mut q = sqlx::query_as::<_, GoalRowDb>(sql).bind(owner_ids);
    for filter in filters {
        q = match filter {
            GoalFilter::Schema(value) => q.bind(value),
            GoalFilter::States(value) => q.bind(value),
            GoalFilter::Evidence(value) => q.bind(value),
            GoalFilter::Unmotivated => q,
            GoalFilter::MotivatedBy(value)
            | GoalFilter::MemoryPins(value)
            | GoalFilter::Ids(value)
            | GoalFilter::Handles(value) => q.bind(value),
            GoalFilter::Cursor(handle, goal_id) => q.bind(handle).bind(goal_id),
        };
    }
    let mut rows = q.fetch_all(&mut *connection).await.map_err(map_err)?;
    let limit = usize::try_from(req.limit)
        .map_err(|_| StorageError::Internal("query limit does not fit usize".into()))?;
    let next_cursor = if rows.len() > limit {
        rows.truncate(limit);
        rows.last().map(|row| QueryCursor::Goal {
            handle: row.handle,
            goal_id: proxiima_core::GoalId::new(row.goal_id),
        })
    } else {
        None
    };
    let mut goals = rows
        .into_iter()
        .map(goal_row_from_db)
        .collect::<Result<Vec<_>, _>>()?;
    filter_goal_memory_references(connection, owner_ids, &mut goals).await?;
    Ok((goals, next_cursor))
}

/// Project exact motivation and assignment pins through the same visibility
/// boundary as Memory reads.
async fn filter_goal_memory_references(
    connection: &mut PgConnection,
    owner_ids: &[uuid::Uuid],
    rows: &mut [GoalRow],
) -> Result<(), StorageError> {
    let candidates: Vec<uuid::Uuid> = rows
        .iter()
        .flat_map(|row| {
            row.historical_assignment
                .map(proxiima_core::MemoryId::into_inner)
                .into_iter()
                .chain(row.motivated_by.iter().map(|id| id.into_inner()))
        })
        .collect();
    if candidates.is_empty() || owner_ids.is_empty() {
        return Ok(());
    }

    let visible: std::collections::HashSet<_> =
        load_visible_perspective_ids(connection, owner_ids, &candidates)
            .await?
            .into_iter()
            .collect();

    for row in rows {
        if row
            .historical_assignment
            .is_some_and(|id| !visible.contains(&id.into_inner()))
        {
            row.historical_assignment = None;
        }
        row.motivated_by
            .retain(|id| visible.contains(&id.into_inner()));
    }
    Ok(())
}

async fn load_visible_perspective_ids(
    connection: &mut PgConnection,
    owner_ids: &[uuid::Uuid],
    candidates: &[uuid::Uuid],
) -> Result<Vec<uuid::Uuid>, StorageError> {
    if candidates.is_empty() || owner_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<uuid::Uuid> = sqlx::query_scalar(
        "SELECT t
           FROM proxiima_core.live_memory
          WHERE t = ANY($1::uuid[])
            AND owner_id = ANY($2::uuid[])
            AND kind = 'perspective'::proxiima_core.memory_kind",
    )
    .bind(candidates)
    .bind(owner_ids)
    .fetch_all(&mut *connection)
    .await
    .map_err(map_err)?
    .into_iter()
    .collect();
    Ok(rows)
}

/// The time a Goal `t` was minted at, decoded by the shared UUID timestamp function.
fn t_timestamp_sql(t: &'static str) -> SqlText {
    let mut sql = SqlText::new("proxiima_core.memory_created_at(");
    sql.push(t).push(")");
    sql
}

/// The evidence in force at the goal version `g`: the replay of its series up
/// to `g` (`Proxiima.Goals.evidenceDeclaration`), run once per row by
/// `proxiima_core.goal_evidence_in_force` and read as two arrays in its
/// order. Joined after `g` in every goal page, as `ev`.
const EVIDENCE_IN_FORCE: &str = " CROSS JOIN LATERAL (SELECT \
     COALESCE(array_agg(e.memory_t ORDER BY e.ordinal), '{}'::uuid[]) AS memory_t, \
     COALESCE(array_agg(e.declared_by ORDER BY e.ordinal), '{}'::uuid[]) AS declared_by \
     FROM proxiima_core.goal_evidence_in_force(g.handle, g.t) e) ev";

/// Each prerequisite's current head state, in declared order, as the row
/// policy shows it (`Proxiima.Goals.PrerequisiteHead`).
const PREREQUISITE_STATES: &str = concat!(
    "ARRAY(SELECT ",
    crate::verbs::goal_write::prerequisites::prerequisite_head_state!(
        live,
        "g.owner_id",
        "declared.handle"
    ),
    " FROM unnest(g.prerequisite_handles) WITH ORDINALITY AS declared(handle, ordinal) \
     ORDER BY declared.ordinal)"
);

/// The followed series when the row policy shows its head, else NULL
/// (`Proxiima.Goals.relationShown`).
const FOLLOWS_SHOWN: &str = concat!(
    "CASE WHEN ",
    crate::verbs::goal_write::prerequisites::prerequisite_head_state!(
        live,
        "g.owner_id",
        "g.follows_handle"
    ),
    " IS NOT NULL THEN g.follows_handle END"
);

/// Whether `g` is the Active or `InProgress` head of its series with no open
/// child, hidden children included (`Proxiima.Goals.closable`: the states
/// `GoalState::may_achieve` admits, so a closable version may be achieved,
/// `Proxiima.Goals.closable_admits_achieve`, and a paused one never is,
/// `Proxiima.Goals.paused_never_closable`), and whether
/// a Goal grant of the session's subject at the head's authority generation
/// works it: the parts of `Proxiima.Goals.completionOffered` the engine
/// cannot read. Evaluated inside the page statement, so a page of any size
/// reads them with its rows.
const COMPLETION_PARTS: &str = "(g.t = h.t      AND g.state = ANY (ARRAY['Active', 'InProgress']::proxiima_core.goal_state[])      AND NOT proxiima_core.goal_children_open(g.handle)) AS closable,      EXISTS (SELECT 1 FROM proxiima_core.goal_grants_held() held              WHERE held.goal_handle = g.handle                AND held.controller_generation = h.authority_generation                AND held.goal_access = 'works'::proxiima_core.goal_access) AS grant_works";

/// The columns of a goal row, as [`GoalRowDb`] reads them. `g` is the goal
/// version, `h` its series head and `ev` its [`EVIDENCE_IN_FORCE`].
fn goal_columns() -> SqlText {
    // `changed_at` comes from this version's `t`. `set_at` comes from the
    // series' first version, the least `t` among its rows.
    let created_at = t_timestamp_sql("g.t");
    let set_at = t_timestamp_sql(
        "(SELECT series.t FROM proxiima_core.goal series \
           WHERE series.handle = g.handle ORDER BY series.t LIMIT 1)",
    );
    let mut sql = SqlText::new("g.handle, g.t AS goal_id, ");
    sql.push_text(&created_at)
        .push(" AS created_at, ")
        .push_text(&set_at)
        .push(
            " AS set_at, \
         h.schema_id, \
         g.owner_id, g.\"by\", g.via, g.title, g.text, g.state, \
         g.dependency_t AS dependency_goal_ids, \
         g.assignment_t AS assignment, \
         g.motivated_by, \
         ev.memory_t AS evidence, \
         ev.declared_by AS evidence_declared_by, \
         g.parent_handle, \
         g.prerequisite_handles AS prerequisites, ",
        )
        .push(PREREQUISITE_STATES)
        .push(
            " AS prerequisite_states, \
         g.change_kind, g.change_pending, g.change_reason, g.change_note, ",
        )
        .push(FOLLOWS_SHOWN)
        .push(" AS follows, ")
        .push(COMPLETION_PARTS);
    sql
}

fn goal_page_sql(req: &QueryRequest, filters: &[GoalFilter]) -> SqlText {
    let has_goal_ids = !req.goal_ids.is_empty();
    let fetch_limit = page_fetch_limit(req);
    let heads_only = matches!(req.supersession, SupersessionStatus::HeadsOnly) && !has_goal_ids;
    if heads_only
        && filters.iter().all(|filter| {
            !matches!(
                filter,
                GoalFilter::Unmotivated
                    | GoalFilter::MotivatedBy(_)
                    | GoalFilter::Evidence(_)
                    | GoalFilter::MemoryPins(_)
            )
        })
    {
        return audience_head_page_sql(filters, fetch_limit);
    }
    let from = if heads_only {
        "FROM proxiima_core.goal_head h \
         JOIN proxiima_core.goal g ON g.handle = h.handle AND g.t = h.t"
    } else {
        "FROM proxiima_core.goal g \
         JOIN proxiima_core.goal_head h ON h.handle = g.handle"
    };
    let columns = goal_columns();
    let mut sql = evidence_candidates(filters);
    sql.push("SELECT ")
        .push_text(&columns)
        .push(" ")
        .push(from)
        .push(EVIDENCE_IN_FORCE)
        .push(" WHERE g.owner_id = ANY($1::uuid[])");
    append_goal_filters(&mut sql, filters, |filter, next| {
        filter.predicate(next, heads_only)
    });
    // `Proxiima.Query.goalPageKeys`.
    sql.push(" ORDER BY g.handle DESC, g.t DESC LIMIT ")
        .push_u64(fetch_limit);
    sql
}

/// The series a filter may keep, each materialized before any row is
/// replayed: a series' rows can keep a handle in force only when one of them
/// declared it, and a version's motivations are its own, so the GIN indexes
/// on `evidence_t` and `motivated_by` find every candidate. Without the fence
/// PostgreSQL pushes the replay onto every head (`GoalFilter::predicate`).
fn evidence_candidates(filters: &[GoalFilter]) -> SqlText {
    let mut sql = SqlText::new("");
    let mut next = 2_u32;
    let mut first = true;
    for filter in filters {
        let at = u64::from(next);
        next += filter.bind_count();
        let declares = match filter {
            GoalFilter::Evidence(_) => {
                let mut declares = SqlText::new("c.evidence_t @> ARRAY[$");
                declares.push_u64(at).push("::uuid]");
                declares
            }
            GoalFilter::MemoryPins(_) => {
                let visible = visible_pins(at);
                let mut declares = SqlText::new("(c.evidence_t && ");
                declares
                    .push_text(&visible)
                    .push(" OR c.motivated_by && ")
                    .push_text(&visible)
                    .push(")");
                declares
            }
            GoalFilter::Schema(_)
            | GoalFilter::States(_)
            | GoalFilter::Unmotivated
            | GoalFilter::MotivatedBy(_)
            | GoalFilter::Ids(_)
            | GoalFilter::Handles(_)
            | GoalFilter::Cursor(..) => continue,
        };
        sql.push(if first { "WITH " } else { ", " })
            .push("evidence_candidates_")
            .push_u64(at)
            .push_text(&materialized_goal_candidates(1, &declares))
            .push(" ");
        first = false;
    }
    sql
}

/// ` AS MATERIALIZED (...)`: the distinct handles of the owners bound at
/// `$owners` whose rows satisfy `declares`, a predicate on `c`. The one
/// fence every reader of a Goal's replayed evidence puts before the fold
/// (`goal_evidence_in_force`), so PostgreSQL cannot push the replay onto
/// every head.
pub(super) fn materialized_goal_candidates(owners: u64, declares: &SqlText) -> SqlText {
    let mut sql = SqlText::new(
        " AS MATERIALIZED (SELECT DISTINCT c.handle FROM proxiima_core.goal c \
         WHERE c.owner_id = ANY($",
    );
    sql.push_u64(owners)
        .push("::uuid[]) AND ")
        .push_text(declares)
        .push(")");
    sql
}

/// The readable exact memory versions among the pins bound at `$at`. A
/// guessed or forgotten version must not select a Goal; the live view
/// applies the same audience rules as the root read.
fn visible_pins(at: u64) -> SqlText {
    let mut visible =
        SqlText::new("ARRAY(SELECT pin.t FROM proxiima_core.live_memory pin WHERE pin.t = ANY($");
    visible
        .push_u64(at)
        .push("::uuid[]) AND pin.owner_id = ANY($1::uuid[]))");
    visible
}

/// Append each filter's predicate, numbering its binds from `$2` (`$1` is the
/// owner list).
fn append_goal_filters(
    sql: &mut SqlText,
    filters: &[GoalFilter],
    predicate: impl Fn(&GoalFilter, u32) -> SqlText,
) {
    let mut next = 2_u32;
    for filter in filters {
        sql.push_text(&predicate(filter, next));
        next += filter.bind_count();
    }
}

/// Current goals by series handle, newest first, filtered by what the head or
/// the goal's state says: each owner's heads are read in order from the
/// owner-leading head index, each head's version is probed by its unique `t`,
/// and an owner stops at the page. The top of the union is contained in the
/// union of each owner's top, so the owners' pages merge into one. A page
/// reads the goals it returns however many goals the store holds, and a reader
/// with few goals does not read the other owners'.
///
/// The join is on `t` alone: it is unique, and a second equality on `handle`
/// makes the planner estimate the join at one row and choose a scan of both
/// tables.
fn owner_head_page_sql(filters: &[GoalFilter], fetch_limit: u64) -> SqlText {
    let columns = goal_columns();
    let mut sql = SqlText::new(
        "SELECT page.* \
         FROM proxiima_core.owners o CROSS JOIN LATERAL ( \
           SELECT ",
    );
    sql.push_text(&columns)
        .push(
            " \
           FROM proxiima_core.goal_head h \
           JOIN proxiima_core.goal g ON g.t = h.t",
        )
        .push(EVIDENCE_IN_FORCE)
        .push(" WHERE h.owner_id = o.owner_id AND g.owner_id = o.owner_id");
    append_goal_filters(&mut sql, filters, GoalFilter::head_predicate);
    sql.push(" ORDER BY h.handle DESC LIMIT ")
        .push_u64(fetch_limit)
        .push(
            " \
         ) page WHERE o.owner_id = ANY($1::uuid[]) \
         ORDER BY page.handle DESC, page.goal_id DESC LIMIT ",
        )
        .push_u64(fetch_limit);
    sql
}

/// Keep the indexed owner stream and merge only explicitly granted Goal heads.
/// Goal controller owners remain selectors, never owner-role entries. A person
/// can hold several grants on one Goal, of their own and of their groups: they
/// are one row before the page is cut.
fn audience_head_page_sql(filters: &[GoalFilter], fetch_limit: u64) -> SqlText {
    let owner = owner_head_page_sql(filters, fetch_limit);
    let columns = goal_columns();
    let mut guests = SqlText::new("SELECT ");
    guests
        .push_text(&columns)
        .push(
            " FROM (SELECT DISTINCT goal_handle, controller_generation \
                      FROM proxiima_core.goal_grants_held() WHERE reads_goal) a \
         JOIN proxiima_core.goal_head h ON h.handle=a.goal_handle \
         JOIN proxiima_core.goal g ON g.t=h.t",
        )
        .push(EVIDENCE_IN_FORCE)
        .push(
            " WHERE a.controller_generation=h.authority_generation \
           AND g.owner_id=ANY($1::uuid[])",
        );
    append_goal_filters(&mut guests, filters, GoalFilter::head_predicate);
    guests
        .push(" ORDER BY h.handle DESC LIMIT ")
        .push_u64(fetch_limit);
    let mut sql = SqlText::new("SELECT * FROM ((");
    sql.push_text(&owner)
        .push(") UNION (")
        .push_text(&guests)
        .push(")) visible ORDER BY handle DESC,goal_id DESC LIMIT ")
        .push_u64(fetch_limit);
    sql
}

/// The statement [`query_goals_on_connection`] runs for `req`: `$1` is the
/// owner list and the filter binds follow in [`goal_filters`] order.
#[cfg(any(test, feature = "testkit"))]
#[doc(hidden)]
#[must_use]
pub fn goal_page_sql_for_tests(req: &QueryRequest) -> SqlText {
    goal_page_sql(req, &goal_filters(req, None))
}

enum GoalFilter {
    Schema(String),
    States(Vec<GoalState>),
    Unmotivated,
    MotivatedBy(Vec<uuid::Uuid>),
    Evidence(uuid::Uuid),
    MemoryPins(Vec<uuid::Uuid>),
    Ids(Vec<uuid::Uuid>),
    Handles(Vec<uuid::Uuid>),
    Cursor(uuid::Uuid, uuid::Uuid),
}

impl GoalFilter {
    fn bind_count(&self) -> u32 {
        match self {
            Self::Cursor(..) => 2,
            Self::Unmotivated => 0,
            Self::Schema(_)
            | Self::States(_)
            | Self::MotivatedBy(_)
            | Self::MemoryPins(_)
            | Self::Evidence(_)
            | Self::Ids(_)
            | Self::Handles(_) => 1,
        }
    }

    /// The predicate in a page that reads heads first (`h`) and probes the
    /// version (`g`): the cursor starts the head scan, the rest is as
    /// [`Self::predicate`] for heads.
    fn head_predicate(&self, placeholder: u32) -> SqlText {
        match self {
            Self::Cursor(_, _) => {
                let mut sql = SqlText::new(" AND (h.handle, h.t) < ($");
                sql.push_u64(u64::from(placeholder))
                    .push(", $")
                    .push_u64(u64::from(placeholder) + 1)
                    .push(")");
                sql
            }
            _ => self.predicate(placeholder, true),
        }
    }

    fn predicate(&self, placeholder: u32, heads_only: bool) -> SqlText {
        let at = u64::from(placeholder);
        let mut sql = SqlText::new("");
        match self {
            Self::Schema(_) => {
                sql.push(" AND h.schema_id = $").push_u64(at);
            }
            Self::States(_) => {
                sql.push(" AND g.state = ANY($")
                    .push_u64(at)
                    .push("::proxiima_core.goal_state[])");
            }
            // `Proxiima.Query.matchesMotivation`.
            Self::Unmotivated => {
                sql.push(" AND g.motivated_by = '{}'::uuid[]");
            }
            Self::MotivatedBy(_) => {
                sql.push(
                    " AND g.t IN (SELECT mi.goal_t \
                    FROM proxiima_core.goal_motivation_index mi \
                   WHERE mi.owner_id = ANY($1::uuid[]) \
                     AND mi.perspective_t = ANY($",
                )
                .push_u64(at)
                .push("::uuid[]))");
            }
            // The evidence in force at `g` holds the id: replayed only on
            // the series [`evidence_candidates`] materialized.
            Self::Evidence(_) => {
                sql.push(" AND g.handle IN (SELECT handle FROM evidence_candidates_")
                    .push_u64(at)
                    .push(") AND $")
                    .push_u64(at)
                    .push("::uuid = ANY(ev.memory_t)");
            }
            // Motivations are the row's own; evidence is what `g` keeps in
            // force. Both are read only on the materialized candidates.
            Self::MemoryPins(_) => {
                let visible = visible_pins(at);
                sql.push(" AND g.handle IN (SELECT handle FROM evidence_candidates_")
                    .push_u64(at)
                    .push(") AND (g.motivated_by && ")
                    .push_text(&visible)
                    .push(" OR ev.memory_t && ")
                    .push_text(&visible)
                    .push(")");
            }
            Self::Ids(_) => {
                sql.push(" AND g.t = ANY($").push_u64(at).push("::uuid[])");
            }
            Self::Handles(_) => {
                sql.push(if heads_only { " AND h." } else { " AND g." })
                    .push("handle = ANY($")
                    .push_u64(at)
                    .push("::uuid[])");
            }
            Self::Cursor(_, _) => {
                sql.push(" AND (g.handle, g.t) < ($")
                    .push_u64(at)
                    .push(", $")
                    .push_u64(at + 1)
                    .push(")");
            }
        }
        sql
    }
}

fn goal_filters(req: &QueryRequest, visible_motivations: Option<&[uuid::Uuid]>) -> Vec<GoalFilter> {
    let mut filters = Vec::new();
    if let Some(schema) = &req.schema_id {
        filters.push(GoalFilter::Schema(schema.as_str().to_owned()));
    }
    // `Proxiima.Goals.stateFilter`. Other streams ignore the state filter.
    if !req.goal_states.is_empty() {
        filters.push(GoalFilter::States(
            req.goal_states.iter().copied().collect(),
        ));
    }
    match &req.motivated_by {
        GoalMotivationFilter::Any => {}
        GoalMotivationFilter::Unmotivated => filters.push(GoalFilter::Unmotivated),
        GoalMotivationFilter::MotivatedBy(perspectives) => {
            filters.push(GoalFilter::MotivatedBy(visible_motivations.map_or_else(
                || perspectives.iter().map(|id| id.into_inner()).collect(),
                <[uuid::Uuid]>::to_vec,
            )));
        }
    }
    if let Some(evidence) = req.evidence_contains {
        filters.push(GoalFilter::Evidence(evidence.into_inner()));
    }
    if !req.goal_memory_pins.is_empty() {
        filters.push(GoalFilter::MemoryPins(
            req.goal_memory_pins
                .iter()
                .map(|id| id.into_inner())
                .collect(),
        ));
    }
    if !req.goal_ids.is_empty() {
        filters.push(GoalFilter::Ids(
            req.goal_ids.iter().map(|id| id.into_inner()).collect(),
        ));
    }
    if !req.goal_handles.is_empty() {
        filters.push(GoalFilter::Handles(req.goal_handles.clone()));
    }
    if let Some(QueryCursor::Goal { handle, goal_id }) = &req.page.after {
        filters.push(GoalFilter::Cursor(*handle, goal_id.into_inner()));
    }
    filters
}
