//! A Goal's prerequisites against its owner's current heads: what a
//! declaration may name, whether a start may proceed, and the readiness a host
//! reads on its own transaction (`Proxiima.Goals.Readiness`).

use proxiima_core::goal_collaboration::GoalHandle;
use proxiima_core::verbs::goal_write::GoalState;
use proxiima_core::{
    GoalChangeKind, GoalHeadReadiness, GoalId, GoalPrerequisites, GoalReadiness, OwnerId,
    PrerequisiteRefusal, PrerequisiteRelation, StorageError, UserId, prerequisite_declarable,
};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::error::map_err;
use crate::lifecycle_scope::PgLifecycleScope;

/// The state of the current head of the series named by the SQL expression
/// `$handle`, when it is a Goal of the owner `$owner` the row policy shows,
/// else NULL (`Proxiima.Goals.PrerequisiteHead`). Goal reads project it per
/// prerequisite; the writes below read it the same way.
///
/// `live` leaves out a forgotten series, which the row policy alone hides only
/// in owner scope: a declaration and a start read it as absent. `stored` is
/// for the judges of a whole history, where a closed Goal may wait on or
/// follow a series forgotten since.
macro_rules! prerequisite_head_state {
    (live, $owner:literal, $handle:literal) => {
        $crate::verbs::goal_write::prerequisites::prerequisite_head_state!(@ $owner, $handle, " AND prerequisite_head.forgotten_at IS NULL)")
    };
    (stored, $owner:literal, $handle:literal) => {
        $crate::verbs::goal_write::prerequisites::prerequisite_head_state!(@ $owner, $handle, ")")
    };
    (@ $owner:literal, $handle:literal, $end:literal) => {
        concat!(
            "(SELECT prerequisite.state FROM proxiima_core.goal_head prerequisite_head \
             JOIN proxiima_core.goal prerequisite ON prerequisite.t = prerequisite_head.t \
             WHERE prerequisite_head.handle = ",
            $handle,
            " AND prerequisite_head.owner_id = ",
            $owner,
            $end
        )
    };
}
pub(crate) use prerequisite_head_state;

/// The table and column a Goal version stores its prerequisites in, by
/// series handle.
pub(crate) const PREREQUISITE_COLUMN: (&str, &str) = ("proxiima_core.goal", "prerequisite_handles");

/// The head state of each of `handles` among `owner`'s Goals, in order.
async fn prerequisite_heads(
    conn: &mut PgConnection,
    owner: &OwnerId,
    handles: &[Uuid],
) -> Result<Vec<Option<GoalState>>, StorageError> {
    sqlx::query_scalar(concat!(
        "SELECT ",
        prerequisite_head_state!(live, "$2", "declared.handle"),
        " FROM unnest($1::uuid[]) WITH ORDINALITY AS declared(handle, ordinal)
          ORDER BY declared.ordinal"
    ))
    .bind(handles)
    .bind(owner.into_inner())
    .fetch_all(conn)
    .await
    .map_err(map_err)
}

/// [`prerequisite_heads`] as `person`'s Goal grants show them: the state of a
/// series the person holds no current reading grant on is NULL. A Goal
/// audience write runs on a platform transaction, whose row policy shows the
/// owner's every Goal.
async fn read_prerequisite_heads(
    conn: &mut PgConnection,
    owner: &OwnerId,
    handles: &[Uuid],
    person: UserId,
) -> Result<Vec<Option<GoalState>>, StorageError> {
    sqlx::query_scalar(concat!(
        "SELECT CASE WHEN EXISTS (
                SELECT 1 FROM proxiima_core.goal_grants_of($3) grant_row
                  JOIN proxiima_core.goal_head granted
                    ON granted.handle = grant_row.goal_handle
                   AND granted.authority_generation = grant_row.controller_generation
                 WHERE grant_row.goal_handle = declared.handle AND grant_row.reads_goal)
            THEN ",
        prerequisite_head_state!(live, "$2", "declared.handle"),
        " END FROM unnest($1::uuid[]) WITH ORDINALITY AS declared(handle, ordinal)
          ORDER BY declared.ordinal"
    ))
    .bind(handles)
    .bind(owner.into_inner())
    .bind(person.into_inner())
    .fetch_all(conn)
    .await
    .map_err(map_err)
}

fn uuids(prerequisites: &GoalPrerequisites) -> Vec<Uuid> {
    prerequisites
        .handles()
        .iter()
        .map(|handle| handle.into_inner())
        .collect()
}

/// `handles` with each series where `map` says it is now, in order and
/// once: where two series map to one, it keeps the first one's place. A
/// rewrite's stored row and its replay declaration both carry a list this
/// way, so a retry compares the list the row holds.
pub(crate) fn carry(
    handles: &[Uuid],
    map: impl Fn(Uuid) -> Result<Uuid, StorageError>,
) -> Result<Vec<Uuid>, StorageError> {
    let mut carried = Vec::with_capacity(handles.len());
    for handle in handles {
        let after = map(*handle)?;
        if !carried.contains(&after) {
            carried.push(after);
        }
    }
    Ok(carried)
}

/// The prerequisites a stored row holds. Every write admits them through
/// [`GoalPrerequisites::new`], so a repeated series is a defect.
pub(super) fn stored(handles: Vec<Uuid>) -> Result<GoalPrerequisites, StorageError> {
    GoalPrerequisites::new(handles.into_iter().map(GoalHandle::new).collect())
        .map_err(|_| StorageError::Internal("a stored Goal names a prerequisite twice".into()))
}

/// The Goal a declaration is made for.
#[derive(Debug, Clone, Copy)]
pub(super) enum Waiter {
    /// A Goal `set` creates: nothing can wait on it yet, so it closes no cycle.
    New,
    /// The series a modify revises.
    Series(Uuid),
    /// A child a decomposition creates under the parent series: the parent
    /// waits on it, so the walk ends at the parent.
    ChildOf(Uuid),
}

/// Admit the prerequisites declared for `waiter` against `owner`'s current
/// heads: each names an open or Achieved series of the owner
/// (`Proxiima.Goals.prerequisiteDeclarable`) that stands to the waiter as
/// [`PrerequisiteRelation::Unrelated`] (`Proxiima.Goals.prerequisiteRelationAdmitted`).
///
/// The walk follows what each series waits on: its current head's
/// prerequisites, which must be achieved before it starts, and its children,
/// which must close before it closes (`Proxiima.Goals.GoalState.isOpen`). A
/// prerequisite that reaches the waiter that way would close a cycle, so an
/// ancestor is refused; one that would make the waiter, or a Goal depending
/// on it, depend on its own descendant is refused apart from any cycle
/// ([`relation`]). Every declaration takes the owner's relation lock
/// ([`lock_owner_relations`]) before it reads a head; one that adds an edge
/// into existing Goals takes it exclusive and walks after it, so two opposing
/// declarations cannot both commit: the second walks the first's committed
/// edges (`READ COMMITTED`). Only the owner's own writers declare
/// prerequisites, and they read every Goal of the owner.
pub(super) async fn admit_declared(
    conn: &mut PgConnection,
    owner: &OwnerId,
    declared: &GoalPrerequisites,
    waiter: Waiter,
) -> Result<(), StorageError> {
    if declared.is_empty() {
        return Ok(());
    }
    let handles = uuids(declared);
    if let Waiter::Series(series) = waiter
        && handles.contains(&series)
    {
        return Err(refusal(PrerequisiteRefusal::OwnSeries));
    }
    let hold = match waiter {
        Waiter::New => RelationHold::Naming,
        Waiter::Series(_) | Waiter::ChildOf(_) => RelationHold::Walking,
    };
    lock_owner_relations(conn, owner, hold).await?;
    let heads = prerequisite_heads(conn, owner, &handles).await?;
    if !heads.into_iter().all(prerequisite_declarable) {
        return Err(refusal(PrerequisiteRefusal::NotDeclarable));
    }
    let relation = match waiter {
        Waiter::New => PrerequisiteRelation::Unrelated,
        Waiter::Series(series) => relation(conn, owner, &handles, series, true).await?,
        Waiter::ChildOf(parent) => relation(conn, owner, &handles, parent, false).await?,
    };
    match relation.refusal() {
        Some(why) => Err(refusal(why)),
        None => Ok(()),
    }
}

/// The prefix of an owner's relation lock key, completed by the owner id.
pub(crate) const OWNER_RELATIONS_KEY: &str = "proxiima-goal-prerequisites:";

/// How a declaration holds its owner's relation lock.
#[derive(Debug, Clone, Copy)]
pub(crate) enum RelationHold {
    /// Shared: a set's prerequisites and follow-up only add edges out of the
    /// new Goal, which no edge reaches yet, so two sets do not wait on each
    /// other.
    Naming,
    /// Exclusive: a declaration that adds an edge into existing Goals walks
    /// them, and two opposing ones must not both commit.
    Walking,
}

/// The owner's relation lock, which every declaration of a prerequisite or
/// a follow-up takes before it reads the heads it admits against and holds
/// until its transaction ends. A schema evolution tries it exclusive, so it
/// neither retires nor moves a series a declaration in flight names, and a
/// declaration behind it reads the series as the evolution leaves them
/// (`Proxiima.SchemaEvolution.sourceFenceOrder`).
pub(crate) async fn lock_owner_relations(
    conn: &mut PgConnection,
    owner: &OwnerId,
    hold: RelationHold,
) -> Result<(), StorageError> {
    let lock = match hold {
        RelationHold::Naming => {
            "SELECT pg_advisory_xact_lock_shared(hashtextextended($2 || $1::text, 0))"
        }
        RelationHold::Walking => {
            "SELECT pg_advisory_xact_lock(hashtextextended($2 || $1::text, 0))"
        }
    };
    sqlx::query(lock)
        .bind(owner.into_inner())
        .bind(OWNER_RELATIONS_KEY)
        .execute(&mut *conn)
        .await
        .map_err(map_err)?;
    Ok(())
}

/// How `handles`, declared for a Goal at `anchor`, stand to the owner's
/// current heads. The walk follows what each series waits on: its head's
/// prerequisites and its children. A Goal depends on what a path that starts
/// at one of its prerequisites reaches.
///
/// [`PrerequisiteRelation::ReachesWaiter`] when a declared series reaches
/// the anchor, so the new edges would close a cycle (an ancestor reaches it
/// through its children). Otherwise [`PrerequisiteRelation::Descendant`]
/// when what the declared series reach holds a descendant of a Goal that
/// would then depend on it: the waiter itself, when `anchor_waits` (a
/// modify; a child a decomposition creates has no descendants), or any Goal
/// that already depends on the anchor, through which every new path runs
/// (`Causa.Prerequisites.admitted_prerequisites_depend_on_no_descendant`).
/// A path that starts with a child edge is not a dependency, so a parent's
/// children may wait on each other.
///
/// It walks in the lifecycle scope: a restore would bring back a cycle that
/// ran through a forgotten series.
async fn relation(
    conn: &mut PgConnection,
    owner: &OwnerId,
    handles: &[Uuid],
    anchor: Uuid,
    anchor_waits: bool,
) -> Result<PrerequisiteRelation, StorageError> {
    let lifecycle = PgLifecycleScope::enter(&mut *conn).await?;
    let related = stored_relation(&mut *conn, owner, handles, anchor, anchor_waits).await;
    lifecycle.finish(conn, related).await
}

async fn stored_relation(
    conn: &mut PgConnection,
    owner: &OwnerId,
    handles: &[Uuid],
    anchor: Uuid,
    anchor_waits: bool,
) -> Result<PrerequisiteRelation, StorageError> {
    let (reaches, descendant): (bool, bool) = sqlx::query_as(
        "WITH RECURSIVE reach(handle) AS (
             SELECT declared FROM unnest($1::uuid[]) AS declared
           UNION
             SELECT next.handle
               FROM reach
              CROSS JOIN LATERAL (
                  SELECT unnest(waiting.prerequisite_handles)
                    FROM proxiima_core.goal_head waiting_head
                    JOIN proxiima_core.goal waiting ON waiting.t = waiting_head.t
                   WHERE waiting_head.handle = reach.handle AND waiting_head.owner_id = $3
                  UNION ALL
                  SELECT child.handle
                    FROM proxiima_core.goal child
                    JOIN proxiima_core.goal_head child_head ON child_head.t = child.t
                   WHERE child.owner_id = $3 AND child.parent_handle = reach.handle
              ) AS next(handle)
         ),
         upstream(handle) AS (
             SELECT $2::uuid
           UNION
             SELECT prior.handle
               FROM upstream
              CROSS JOIN LATERAL (
                  SELECT waiting.handle
                    FROM proxiima_core.goal waiting
                    JOIN proxiima_core.goal_head waiting_head ON waiting_head.t = waiting.t
                   WHERE waiting.prerequisite_handles @> ARRAY[upstream.handle]
                     AND waiting.owner_id = $3
                  UNION ALL
                  SELECT child.parent_handle
                    FROM proxiima_core.goal_head child_head
                    JOIN proxiima_core.goal child ON child.t = child_head.t
                   WHERE child_head.handle = upstream.handle AND child_head.owner_id = $3
                     AND child.parent_handle IS NOT NULL
              ) AS prior(handle)
         ),
         waiter(handle) AS (
             SELECT $2::uuid WHERE $4
           UNION
             SELECT waiting.handle
               FROM upstream
               JOIN proxiima_core.goal waiting
                 ON waiting.prerequisite_handles @> ARRAY[upstream.handle]
                AND waiting.owner_id = $3
               JOIN proxiima_core.goal_head waiting_head ON waiting_head.t = waiting.t
         ),
         lineage(ancestor) AS (
             SELECT child.parent_handle
               FROM reach
               JOIN proxiima_core.goal_head child_head
                 ON child_head.handle = reach.handle AND child_head.owner_id = $3
               JOIN proxiima_core.goal child ON child.t = child_head.t
              WHERE child.parent_handle IS NOT NULL
           UNION
             SELECT parent.parent_handle
               FROM lineage
               JOIN proxiima_core.goal_head parent_head
                 ON parent_head.handle = lineage.ancestor AND parent_head.owner_id = $3
               JOIN proxiima_core.goal parent ON parent.t = parent_head.t
              WHERE parent.parent_handle IS NOT NULL
         )
         SELECT EXISTS (SELECT 1 FROM reach WHERE reach.handle = $2),
                EXISTS (SELECT 1 FROM lineage JOIN waiter ON waiter.handle = lineage.ancestor)",
    )
    .bind(handles)
    .bind(anchor)
    .bind(owner.into_inner())
    .bind(anchor_waits)
    .fetch_one(&mut *conn)
    .await
    .map_err(map_err)?;
    Ok(if reaches {
        PrerequisiteRelation::ReachesWaiter
    } else if descendant {
        PrerequisiteRelation::Descendant
    } else {
        PrerequisiteRelation::Unrelated
    })
}

/// Whether the current heads of `owners` keep the rules a declaration is
/// admitted by, for a write that sets prerequisites without declaring them:
/// an import and a schema evolution. `Some` names the first rule a head
/// breaks, in [`relation`]'s order: a cycle through prerequisites and
/// decomposition, then a Goal that depends on its own descendant
/// (`Proxiima.Goals.prerequisiteRelationAdmitted`). The cycle walk starts at
/// every edge, so parents alone that name each other are one; the
/// dependency walk starts at a prerequisite edge, as only such a path is a
/// dependency. A head's own series is a cycle of one step here; the row
/// constraint refuses it first.
pub(crate) async fn owner_heads_refusal(
    conn: &mut PgConnection,
    owners: &[Uuid],
) -> Result<Option<PrerequisiteRefusal>, StorageError> {
    let (cycle, descendant): (bool, bool) = sqlx::query_as(
        "WITH RECURSIVE head AS (
             SELECT g.handle, g.parent_handle, g.prerequisite_handles
               FROM proxiima_core.goal_head h
               JOIN proxiima_core.goal g ON g.t = h.t
              WHERE h.owner_id = ANY($1::uuid[])
         ),
         edge(waiter, waits_on) AS (
             SELECT head.handle, waits_on
               FROM head CROSS JOIN unnest(head.prerequisite_handles) AS waits_on
           UNION ALL
             SELECT head.parent_handle, head.handle FROM head WHERE head.parent_handle IS NOT NULL
         ),
         reach(start, handle) AS (
             SELECT head.handle, waits_on
               FROM head CROSS JOIN unnest(head.prerequisite_handles) AS waits_on
           UNION
             SELECT reach.start, edge.waits_on FROM reach JOIN edge ON edge.waiter = reach.handle
         ),
         around(start, handle) AS (
             SELECT edge.waiter, edge.waits_on FROM edge
           UNION
             SELECT around.start, edge.waits_on FROM around JOIN edge ON edge.waiter = around.handle
         ),
         ancestor(handle, ancestor) AS (
             SELECT head.handle, head.parent_handle FROM head WHERE head.parent_handle IS NOT NULL
           UNION
             SELECT ancestor.handle, head.parent_handle
               FROM ancestor JOIN head ON head.handle = ancestor.ancestor
              WHERE head.parent_handle IS NOT NULL
         )
         SELECT EXISTS (SELECT 1 FROM around WHERE around.start = around.handle),
                EXISTS (
                    SELECT 1 FROM reach
                      JOIN ancestor
                        ON ancestor.handle = reach.handle AND ancestor.ancestor = reach.start
                )",
    )
    .bind(owners)
    .fetch_one(&mut *conn)
    .await
    .map_err(map_err)?;
    Ok(if cycle {
        PrerequisiteRelation::ReachesWaiter.refusal()
    } else if descendant {
        PrerequisiteRelation::Descendant.refusal()
    } else {
        None
    })
}

/// Whether every recorded start among the Goal versions of `owners` was
/// admitted by its prerequisites (`Proxiima.Goals.startAdmitted`), read at
/// their current heads: a start commits only while each is Achieved, and
/// Achieved is terminal, so each is Achieved at its head still. A version
/// that records no change, written before changes were recorded, is held to
/// nothing. A writer's start is admitted by this rule; an owner import
/// carries rows another store wrote. The change is compared as text: a
/// schema evolution judges history in the migration transaction that may
/// have added the `start` label (0092, SQLSTATE 55P04).
pub(crate) async fn owner_starts_refusal(
    conn: &mut PgConnection,
    owners: &[Uuid],
) -> Result<Option<String>, StorageError> {
    let named: Vec<(Uuid, Option<GoalState>)> = sqlx::query_as(concat!(
        "SELECT g.t, ",
        prerequisite_head_state!(stored, "g.owner_id", "declared.handle"),
        " FROM proxiima_core.goal g
          CROSS JOIN LATERAL unnest(g.prerequisite_handles) AS declared(handle)
          WHERE g.owner_id = ANY($1::uuid[])
            AND g.change_kind::text = 'start'
          ORDER BY g.t"
    ))
    .bind(owners)
    .fetch_all(&mut *conn)
    .await
    .map_err(map_err)?;
    let mut starts = named.chunk_by(|(left, _), (right, _)| left == right);
    Ok(starts.find_map(|start| {
        let readiness = GoalReadiness::of_heads(start.iter().map(|(_, head)| *head));
        (!readiness.admits_start())
            .then(|| format!("{}: {readiness}", PrerequisiteRefusal::NotReady))
    }))
}

/// The refusal of a stored history in which a Goal version whose recorded
/// change carries its prerequisites holds other prerequisites than the
/// version before it in its series.
pub(crate) const PREREQUISITES_NOT_CARRIED: &str =
    "a Goal version's recorded change carries the prerequisites of the version before it";

/// The refusal of a stored history in which the first version of a series
/// records a change other than a set or a decomposed child.
pub(crate) const SERIES_BEGINS_BORN: &str =
    "a Goal series begins with a version that records a set or a decomposed child";

/// The refusal of a stored history in which a version that records a set or
/// a decomposed child follows another version of its series.
pub(crate) const SERIES_BORN_ONCE: &str =
    "a Goal version that records a set or a decomposed child begins its series";

/// The refusal of a stored history in which a version's recorded change is
/// not the lifecycle step from the version before it in its series.
pub(crate) const CHANGE_NOT_ITS_STEP: &str =
    "a Goal version's recorded change is the lifecycle step from the version before it";

/// The refusal of a stored history in which a version that records a set
/// names a parent, or one that records a decomposed child names none.
pub(crate) const BIRTH_NOT_ITS_SHAPE: &str =
    "a Goal version that records a set names no parent and a decomposed child names its parent";

/// The refusal of a stored history in which a version that records no
/// change waits on a series, follows one up, or follows a version that
/// records its change.
pub(crate) const UNRECORDED_NOT_LEGACY: &str = "a Goal version that records no change was written before changes, prerequisites and follow-ups were recorded";

/// The first rule the Goal history of `owners` breaks, as one owner import
/// or schema evolution judges the rows it leaves: its heads
/// ([`owner_heads_refusal`]), every version's recorded change
/// ([`owner_revisions_refusal`]), the lineage each version stands in
/// ([`owner_relations_refusal`]), the order the writes that left
/// them committed in ([`super::order::owner_order_refusal`]), every
/// recorded start ([`owner_starts_refusal`]), the mark of every forgotten
/// series ([`owner_forgotten_refusal`]) and the parent of every open head
/// ([`owner_forest_refusal`]).
pub(crate) async fn owner_history_refusal(
    conn: &mut PgConnection,
    owners: &[Uuid],
) -> Result<Option<String>, StorageError> {
    if let Some(refusal) = owner_heads_refusal(conn, owners).await? {
        return Ok(Some(refusal.to_string()));
    }
    if let Some(rule) = owner_revisions_refusal(conn, owners).await? {
        return Ok(Some(rule.to_owned()));
    }
    if let Some(rule) = owner_relations_refusal(conn, owners).await? {
        return Ok(Some(rule));
    }
    if let Some(rule) = super::order::owner_order_refusal(conn, owners).await? {
        return Ok(Some(rule.to_owned()));
    }
    if let Some(rule) = owner_starts_refusal(conn, owners).await? {
        return Ok(Some(rule));
    }
    if let Some(rule) = owner_forgotten_refusal(conn, owners).await? {
        return Ok(Some(rule.to_owned()));
    }
    owner_forest_refusal(conn, owners).await
}

/// The refusal of a mark no forget leaves.
const FORGOTTEN_AND_NEEDED: &str =
    "a forgotten Goal is open, or an open Goal waits on a forgotten one";

/// Whether a forgotten series of `owners` is open at its head
/// (`Proxiima.ForgetRestore.only_a_closed_goal_is_forgotten`), or an open head
/// waits on a forgotten series
/// (`Proxiima.ForgetRestore.no_open_goal_waits_on_a_forgotten_one`).
async fn owner_forgotten_refusal(
    conn: &mut PgConnection,
    owners: &[Uuid],
) -> Result<Option<&'static str>, StorageError> {
    let refused: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM proxiima_core.goal_head h
               JOIN proxiima_core.goal g ON g.t = h.t
              WHERE h.owner_id = ANY($1)
                AND g.state NOT IN ('Achieved', 'Abandoned')
                AND (h.forgotten_at IS NOT NULL OR EXISTS (
                     SELECT 1 FROM proxiima_core.goal_head awaited
                      WHERE awaited.handle = ANY(g.prerequisite_handles)
                        AND awaited.forgotten_at IS NOT NULL)))",
    )
    .bind(owners)
    .fetch_one(conn)
    .await
    .map_err(map_err)?;
    Ok(refused.then_some(FORGOTTEN_AND_NEEDED))
}

/// The refusal of current heads that leave an open Goal under a closed one.
const OPEN_UNDER_CLOSED: &str = "an open Goal stands under an Achieved or Abandoned parent";

/// Whether an open head of `owners` stands under an Achieved or Abandoned
/// parent head (`Causa.GoalForestInv.noOpenUnderClosed`), read from the heads
/// alone: a version that records no change leaves no close to order
/// ([`super::order::owner_order_refusal`] judges a recorded one), yet its
/// state is the series' state. A schema evolution checks the same heads over
/// the whole store before its history (`validate_goal_parents`).
async fn owner_forest_refusal(
    conn: &mut PgConnection,
    owners: &[Uuid],
) -> Result<Option<String>, StorageError> {
    let open_under_closed: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM proxiima_core.goal_head ch
               JOIN proxiima_core.goal child ON child.t = ch.t
               JOIN proxiima_core.goal_head ph ON ph.handle = child.parent_handle
               JOIN proxiima_core.goal parent ON parent.t = ph.t
              WHERE ch.owner_id = ANY($1::uuid[])
                AND child.state NOT IN ('Achieved', 'Abandoned')
                AND parent.state IN ('Achieved', 'Abandoned'))",
    )
    .bind(owners)
    .fetch_one(&mut *conn)
    .await
    .map_err(map_err)?;
    Ok(open_under_closed.then(|| OPEN_UNDER_CLOSED.to_owned()))
}

/// Whether no Goal version of `owners` waits on an ancestor or a descendant
/// of its series, however deep (`Proxiima.Goals.prerequisiteRelationAdmitted`),
/// read without an order between versions of different series, which the
/// rows do not record. A series keeps the parent of its birth on every version
/// (`Proxiima.Goals.parentRevision`: the row trigger `goal_parent_fixed`, and
/// an evolution's own parent check where the trigger lets a mapped row
/// through), so its ancestors reach it through their children from its birth
/// on, and a descendant is one from its own birth, which came before any
/// version naming it. Waits that other series may have superseded in between
/// are judged at the heads ([`owner_heads_refusal`]) and in the order they
/// required ([`super::order::owner_order_refusal`]).
async fn owner_relations_refusal(
    conn: &mut PgConnection,
    owners: &[Uuid],
) -> Result<Option<String>, StorageError> {
    let (ancestor, descendant): (bool, bool) = sqlx::query_as(
        "WITH RECURSIVE birth AS (
             SELECT DISTINCT ON (handle) handle, parent_handle
               FROM proxiima_core.goal
              WHERE owner_id = ANY($1::uuid[])
              ORDER BY handle, t
         ),
         lineage(handle, ancestor) AS (
             SELECT handle, parent_handle FROM birth WHERE parent_handle IS NOT NULL
           UNION
             SELECT lineage.handle, birth.parent_handle
               FROM lineage JOIN birth ON birth.handle = lineage.ancestor
              WHERE birth.parent_handle IS NOT NULL
         ),
         waits(handle, waits_on) AS (
             SELECT g.handle, waits_on
               FROM proxiima_core.goal g CROSS JOIN unnest(g.prerequisite_handles) AS waits_on
              WHERE g.owner_id = ANY($1::uuid[])
         )
         SELECT EXISTS (SELECT 1 FROM waits JOIN lineage
                          ON lineage.handle = waits.handle AND lineage.ancestor = waits.waits_on),
                EXISTS (SELECT 1 FROM waits JOIN lineage
                          ON lineage.handle = waits.waits_on AND lineage.ancestor = waits.handle)",
    )
    .bind(owners)
    .fetch_one(&mut *conn)
    .await
    .map_err(map_err)?;
    let relation = if ancestor {
        PrerequisiteRelation::ReachesWaiter
    } else if descendant {
        PrerequisiteRelation::Descendant
    } else {
        PrerequisiteRelation::Unrelated
    };
    Ok(relation.refusal().map(|refusal| refusal.to_string()))
}

/// Whether every Goal version of `owners` that records its change agrees with
/// the operation that change names. A set and a decomposed child begin their
/// series and only they do (a series enters only by a birth, `Causa.GoalStep`,
/// in `Proxiima.Goals.birthState`, which the store's change and state check
/// holds; `Proxiima.Goals.lifecycle` refuses a set on every head and births the
/// child as a new series), a set naming no parent and a child its parent
/// (`Proxiima.Goals.parentRevision`); any other recorded change is the
/// lifecycle step from the version before it ([`GoalChangeKind::after`]), and
/// holds the prerequisites that change makes of that version's
/// (`Proxiima.Goals.prerequisiteRevision`), its own list taken as what the
/// change declared: a lifecycle change carries the list, while a modify may
/// have declared its own. A series' versions leave it only with their whole
/// owner, so the version before one is the one its change was written on; a
/// schema evolution keeps each series whole and in order
/// (`Proxiima.SchemaEvolution.MappingCheck.goalSeriesWholeInOrder`), so an
/// evolved series agrees as its source did. A version that records no change
/// was written before changes were recorded, which began with prerequisites and
/// follow-ups (migrations 0096 and 0097 ship together): it waits on nothing,
/// follows up nothing and follows no recorded version of its series, and is
/// held to nothing else, its state standing as the predecessor of the first
/// recorded change, so the first recorded change after it is a lifecycle step
/// like any other. A writer stores only what this admits; an owner import and a
/// schema evolution carry rows another store or step wrote.
pub(crate) async fn owner_revisions_refusal(
    conn: &mut PgConnection,
    owners: &[Uuid],
) -> Result<Option<&'static str>, StorageError> {
    type Version = (
        Uuid,
        Option<GoalChangeKind>,
        GoalState,
        Option<Uuid>,
        Vec<Uuid>,
        bool,
    );
    let versions: Vec<Version> = sqlx::query_as(
        "SELECT handle, change_kind, state, parent_handle, prerequisite_handles,
                follows_handle IS NOT NULL
           FROM proxiima_core.goal
          WHERE owner_id = ANY($1::uuid[]) ORDER BY handle, t",
    )
    .bind(owners)
    .fetch_all(&mut *conn)
    .await
    .map_err(map_err)?;
    // The series, state and prerequisites of the version before, and
    // whether any version of the series so far recorded its change.
    let mut prior: Option<(Uuid, GoalState, GoalPrerequisites, bool)> = None;
    for (series, change, state, parent, handles, follows) in versions {
        let held = stored(handles)?;
        let before = prior
            .as_ref()
            .filter(|(prior_series, ..)| *prior_series == series);
        let recorded_before = before.is_some_and(|(.., recorded)| *recorded);
        let refusal = match change {
            None => {
                (recorded_before || !held.is_empty() || follows).then_some(UNRECORDED_NOT_LEGACY)
            }
            Some(change) => recorded_refusal(
                change,
                state,
                parent.is_some(),
                before.map(|(_, state, held, _)| (*state, held)),
                &held,
            ),
        };
        if refusal.is_some() {
            return Ok(refusal);
        }
        prior = Some((series, state, held, recorded_before || change.is_some()));
    }
    Ok(None)
}

/// Why a version that records `change`, in `state` and naming a parent or
/// not, disagrees with the operation `change` names after `before`, the
/// state and prerequisites of the version before it in its series.
fn recorded_refusal(
    change: GoalChangeKind,
    state: GoalState,
    parented: bool,
    before: Option<(GoalState, &GoalPrerequisites)>,
    held: &GoalPrerequisites,
) -> Option<&'static str> {
    let birth = match change {
        GoalChangeKind::Set => Some(false),
        GoalChangeKind::DecomposeChild => Some(true),
        GoalChangeKind::Modify
        | GoalChangeKind::Start
        | GoalChangeKind::Release
        | GoalChangeKind::Pause
        | GoalChangeKind::Resume
        | GoalChangeKind::Abandon
        | GoalChangeKind::Achieve => None,
    };
    match (birth, before) {
        (Some(_), Some(_)) => Some(SERIES_BORN_ONCE),
        (Some(child), None) => (child != parented).then_some(BIRTH_NOT_ITS_SHAPE),
        (None, Some((prior, carried))) => {
            if change.after(prior) != Some(state) {
                Some(CHANGE_NOT_ITS_STEP)
            } else if GoalPrerequisites::revise(change, Some(held.clone()), carried) != *held {
                Some(PREREQUISITES_NOT_CARRIED)
            } else {
                None
            }
        }
        (None, None) => Some(SERIES_BEGINS_BORN),
    }
}

/// Admit each child's declared prerequisites under the series `parent` a
/// decomposition creates them beneath ([`Waiter::ChildOf`]).
pub(super) async fn admit_children(
    conn: &mut PgConnection,
    req: &proxiima_core::verbs::goal_write::DecomposeGoalAtomicRequest<'_>,
    parent: Uuid,
) -> Result<(), StorageError> {
    let declared = req.children.iter().map(|child| &child.prerequisites);
    for prerequisites in declared.filter(|prerequisites| !prerequisites.is_empty()) {
        admit_declared(conn, &req.owner, prerequisites, Waiter::ChildOf(parent)).await?;
    }
    Ok(())
}

/// Refuse a start whose prerequisites are not all Achieved at their current
/// heads (`Proxiima.Goals.startAdmitted`). Achieved is terminal, so a head
/// read as Achieved stays so; the start holds its own series, whose head
/// names `prerequisites`, so the list cannot change under it.
pub(super) async fn ensure_ready(
    conn: &mut PgConnection,
    owner: &OwnerId,
    prerequisites: &GoalPrerequisites,
    reader: Option<UserId>,
) -> Result<(), StorageError> {
    let handles = uuids(prerequisites);
    let heads = match reader {
        None => prerequisite_heads(conn, owner, &handles).await?,
        Some(person) => read_prerequisite_heads(conn, owner, &handles, person).await?,
    };
    let readiness = GoalReadiness::of_heads(heads);
    if readiness.admits_start() {
        Ok(())
    } else {
        Err(StorageError::ConstraintViolation(format!(
            "{}: {readiness}",
            PrerequisiteRefusal::NotReady
        )))
    }
}

fn refusal(refusal: PrerequisiteRefusal) -> StorageError {
    StorageError::ConstraintViolation(refusal.to_string())
}

/// The current head of `owner`'s Goal series `goal` and its readiness, read
/// on the caller's transaction with the start guard's own reading. The head
/// version's lifecycle lock is held until that transaction ends, so no edit
/// or lifecycle change of the series commits before it; `None` when the
/// series is not one of the owner's Goals the transaction shows.
///
/// The hold serializes only under `READ COMMITTED`, where the read after the
/// lock sees what committed before it; a snapshot taken earlier would still
/// show a head an edit has replaced, so any other isolation is refused
/// before anything is read or locked.
///
/// # Errors
///
/// [`StorageError::Refused`] with [`proxiima_core::StorageRule::ReadCommittedRequired`]
/// on any other isolation; [`StorageError::Retryable`] when the head moved
/// before it was held; database errors.
pub(crate) async fn held_goal_readiness(
    conn: &mut PgConnection,
    owner: &OwnerId,
    goal: GoalHandle,
) -> Result<Option<GoalHeadReadiness>, StorageError> {
    let isolation: String = sqlx::query_scalar("SHOW transaction_isolation")
        .fetch_one(&mut *conn)
        .await
        .map_err(map_err)?;
    if isolation != "read committed" {
        return Err(StorageError::Refused {
            rule: proxiima_core::StorageRule::ReadCommittedRequired,
            detail: "a held Goal readiness read requires READ COMMITTED".into(),
        });
    }
    let head: Option<Uuid> = sqlx::query_scalar(
        "SELECT t FROM proxiima_core.goal_head
          WHERE handle = $1 AND owner_id = $2 AND forgotten_at IS NULL",
    )
    .bind(goal.into_inner())
    .bind(owner.into_inner())
    .fetch_optional(&mut *conn)
    .await
    .map_err(map_err)?;
    let Some(head) = head else {
        return Ok(None);
    };
    crate::verbs::forget::lock_lifecycle_targets_tx(conn, &[head]).await?;
    let row: Option<(Uuid, GoalState, Vec<Uuid>)> = sqlx::query_as(
        "SELECT g.t, g.state, g.prerequisite_handles
           FROM proxiima_core.goal_head h
           JOIN proxiima_core.goal g ON g.t = h.t
          WHERE h.handle = $1 AND h.owner_id = $2 AND h.forgotten_at IS NULL",
    )
    .bind(goal.into_inner())
    .bind(owner.into_inner())
    .fetch_optional(&mut *conn)
    .await
    .map_err(map_err)?;
    let Some((t, state, prerequisites)) = row else {
        return Ok(None);
    };
    if t != head {
        return Err(StorageError::Retryable(
            "goal head moved while its readiness was read".into(),
        ));
    }
    let heads = prerequisite_heads(conn, owner, &prerequisites).await?;
    Ok(Some(GoalHeadReadiness {
        head: GoalId::new(t),
        state,
        readiness: GoalReadiness::of_heads(heads),
    }))
}

#[cfg(test)]
#[path = "prerequisites_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "prerequisites_retry_tests.rs"]
mod retry_tests;
