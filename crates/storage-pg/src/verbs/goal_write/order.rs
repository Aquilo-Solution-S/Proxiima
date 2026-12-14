//! The order in which a stored Goal history's versions committed, as far as
//! the rows guarantee it: an owner import or a schema evolution carries rows
//! no write of this store ordered, and refuses them when no order of writes
//! leaves them.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use proxiima_core::StorageError;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::error::map_err;

/// The refusal of a stored history whose versions no order of writes leaves.
pub(crate) const ORDER_CONTRADICTED: &str =
    "a Goal version comes after every version its relations required before it";

/// One stored Goal version, as the order reads it.
#[derive(Debug, Clone, sqlx::FromRow)]
struct Version {
    owner_id: Uuid,
    handle: Uuid,
    t: Uuid,
    change: Option<String>,
    state: String,
    parent_handle: Option<Uuid>,
    follows_handle: Option<Uuid>,
    prerequisite_handles: Vec<Uuid>,
    dependency_t: Vec<Uuid>,
}

/// Whether the Goal versions of `owners` admit an order of the writes that
/// left them, read from one query of their rows.
pub(super) async fn owner_order_refusal(
    conn: &mut PgConnection,
    owners: &[Uuid],
) -> Result<Option<&'static str>, StorageError> {
    // States and changes are read as text: a schema evolution judges history
    // in the migration transaction that may have added a label (0092,
    // SQLSTATE 55P04).
    let versions: Vec<Version> = sqlx::query_as(
        "SELECT owner_id, handle, t, change_kind::text AS change, state::text AS state,
                parent_handle, follows_handle, prerequisite_handles, dependency_t
           FROM proxiima_core.goal
          WHERE owner_id = ANY($1::uuid[])
          ORDER BY owner_id, handle, t",
    )
    .bind(owners)
    .fetch_all(&mut *conn)
    .await
    .map_err(map_err)?;
    Ok(contradicted(&versions).then_some(ORDER_CONTRADICTED))
}

/// Whether `versions`, sorted by owner, series and `t`, admit no order of
/// commits. Each fact below is one the writes guarantee whatever other
/// series did in between, an edge from what committed in an earlier
/// transaction. No order exists exactly when a chain of these edges comes
/// back to where it began. A fact about a series or version that is not
/// among these rows, or that was never reached, such as an achievement,
/// adds nothing. A declaration's read is an instant of its own, before its
/// version commits: a close takes no lock a declaration holds, so it may
/// commit in between, and a series read open there was closed only after
/// that read.
///
/// - A series' versions in `t` order, each written on the one before
///   (`Proxiima.SchemaEvolution.MappingCheck.goalSeriesWholeInOrder` keeps
///   that order through an evolution).
/// - A series named as a prerequisite was born before each version that
///   waits on it: the version that declared it read its head
///   (`Proxiima.Goals.prerequisiteDeclarable`), and a lifecycle change only
///   carries it. A decomposition admits its children's declarations before
///   it writes any child, so no child names a sibling its own request writes.
/// - A version that declared its list ([`declares`]) read the series it
///   names at one instant before it committed, and an edit read after the
///   version it revises, which it loads first. None of the named series was
///   Abandoned there (`Proxiima.Goals.prerequisiteDeclarable`), so each
///   one's abandon came after that read. A set read the series it follows
///   up Achieved no later than that read (`Proxiima.Goals.followDeclarable`).
///   A version that carries its list read none of it, so it may name a
///   series abandoned since.
/// - A version a dependency pins existed before each version that pins it,
///   which named it by an id only a committed write mints.
/// - The series a set follows up was Achieved before it
///   (`Proxiima.Goals.followDeclarable`).
/// - A parent was born before its child (`Causa.GoalForestInv.parentOlder`),
///   and a recorded decomposition came while the parent was open, before
///   its first Achieved or Abandoned version (`Proxiima.Goals.lifecycle`;
///   the shared lifecycle lock orders a close against it).
/// - A recorded achieve or abandon came after every child closed
///   (`Causa.GoalForestInv.noOpenUnderClosed`), so a child that never closed
///   leaves no order at all. A close that records no change was written
///   before that was recorded, under a guard not every such writer held.
/// - A recorded start came after each prerequisite it holds was Achieved
///   (`Proxiima.Goals.startAdmitted`).
///
/// A version that records no change contributes its place in its series
/// and its state, which it stood in whatever wrote it. Where an order
/// exists, every wait that ended must be one that could have ended first
/// ([`Order::ends_discard`]).
fn contradicted(versions: &[Version]) -> bool {
    let order = Order::of(versions);
    let Some(graph) = order.graph() else {
        return true;
    };
    let component = components(graph.nodes, &graph.edges);
    graph
        .edges
        .iter()
        .any(|&(from, to)| component[from] == component[to])
        || !order.ends_discard(&graph)
}

/// A stored history indexed by series.
struct Order<'a> {
    versions: &'a [Version],
    /// Each series' versions, keyed by owner and handle.
    series: HashMap<(Uuid, Uuid), Range<usize>>,
    /// Each series' children, keyed by owner and the parent's handle.
    children: HashMap<(Uuid, Uuid), Vec<Range<usize>>>,
}

/// The order's edges over versions, then one node per declaration's read.
struct Graph {
    nodes: usize,
    edges: Vec<(usize, usize)>,
}

/// An edge of the waits relation and the versions it stood between: a
/// series' list from the version that set it to the next version that
/// changed it, or a child from its birth on.
struct Stand<'a> {
    owner: Uuid,
    handle: Uuid,
    edge: Edge<'a>,
    from: usize,
    until: Option<usize>,
}

#[derive(Clone, Copy)]
enum Edge<'a> {
    Waits(&'a [Uuid]),
    Child(Uuid),
}

impl<'a> Order<'a> {
    fn of(versions: &'a [Version]) -> Self {
        let mut order = Self {
            versions,
            series: HashMap::new(),
            children: HashMap::new(),
        };
        let mut start = 0;
        for (index, version) in versions.iter().enumerate() {
            let last = versions.get(index + 1).is_none_or(|next| {
                (next.owner_id, next.handle) != (version.owner_id, version.handle)
            });
            if last {
                order
                    .series
                    .insert((version.owner_id, version.handle), start..index + 1);
                if let Some(parent) = versions[start].parent_handle {
                    order
                        .children
                        .entry((version.owner_id, parent))
                        .or_default()
                        .push(start..index + 1);
                }
                start = index + 1;
            }
        }
        order
    }

    fn graph(&self) -> Option<Graph> {
        let versions = self.versions;
        let at: HashMap<(Uuid, Uuid), usize> = versions
            .iter()
            .enumerate()
            .map(|(index, version)| ((version.owner_id, version.t), index))
            .collect();
        let first = |range: &Range<usize>, states: &[&str]| {
            range
                .clone()
                .find(|&index| states.contains(&versions[index].state.as_str()))
        };
        let achieved = |range: &Range<usize>| first(range, &["Achieved"]);
        let closed = |range: &Range<usize>| first(range, &["Achieved", "Abandoned"]);
        let records =
            |index: usize, change: &str| versions[index].change.as_deref() == Some(change);

        let mut graph = Graph {
            nodes: versions.len(),
            edges: Vec::new(),
        };
        let edges = &mut graph.edges;
        for range in self.series.values() {
            let birth = range.start;
            let owner = versions[birth].owner_id;
            let named = |handle: Uuid| self.series.get(&(owner, handle));
            for index in range.start..range.end - 1 {
                edges.push((index, index + 1));
            }
            if let Some(parent) = versions[birth].parent_handle.and_then(named) {
                edges.push((parent.start, birth));
                if let (true, Some(close)) = (records(birth, "decompose_child"), closed(parent)) {
                    edges.push((birth, close));
                }
            }
            let followed = versions[birth]
                .follows_handle
                .and_then(named)
                .and_then(achieved);
            if let Some(achieve) = followed {
                edges.push((achieve, birth));
            }
            for index in range.clone() {
                let version = &versions[index];
                let read = declares(versions, range, index).then(|| {
                    graph.nodes += 1;
                    let read = graph.nodes - 1;
                    edges.push((read, index));
                    if index > birth {
                        edges.push((index - 1, read));
                    }
                    read
                });
                if let (Some(read), Some(achieve), true) = (read, followed, index == birth) {
                    edges.push((achieve, read));
                }
                for prerequisite in version
                    .prerequisite_handles
                    .iter()
                    .filter_map(|h| named(*h))
                {
                    edges.push((prerequisite.start, index));
                    if let (true, Some(achieve)) = (records(index, "start"), achieved(prerequisite))
                    {
                        edges.push((achieve, index));
                    }
                    if let Some(read) = read {
                        edges.push((prerequisite.start, read));
                        if let Some(abandon) = first(prerequisite, &["Abandoned"]) {
                            edges.push((read, abandon));
                        }
                    }
                }
                for &pinned in version
                    .dependency_t
                    .iter()
                    .filter_map(|t| at.get(&(owner, *t)))
                {
                    edges.push((pinned, index));
                }
                if records(index, "achieve") || records(index, "abandon") {
                    for kid in self
                        .children
                        .get(&(owner, version.handle))
                        .into_iter()
                        .flatten()
                    {
                        edges.push((closed(kid)?, index));
                    }
                }
            }
        }
        Some(graph)
    }

    /// Every list a series waited on, from the version that set it until
    /// the next that changed it, and every child from its birth: a carry,
    /// such as a lifecycle change or an edit that omits its list, keeps the
    /// list standing.
    fn stands(&self) -> Vec<Stand<'a>> {
        let versions = self.versions;
        let mut stands = Vec::new();
        for range in self.series.values() {
            let birth = &versions[range.start];
            if let Some(parent) = birth.parent_handle {
                stands.push(Stand {
                    owner: birth.owner_id,
                    handle: parent,
                    edge: Edge::Child(birth.handle),
                    from: range.start,
                    until: None,
                });
            }
            let mut from = range.start;
            for index in range.start + 1..=range.end {
                let list = &versions[from].prerequisite_handles;
                if index < range.end && versions[index].prerequisite_handles == *list {
                    continue;
                }
                if !list.is_empty() {
                    stands.push(Stand {
                        owner: birth.owner_id,
                        handle: birth.handle,
                        edge: Edge::Waits(list),
                        from,
                        until: (index < range.end).then_some(index),
                    });
                }
                from = index;
            }
        }
        stands
    }

    /// Whether every wait that ended can be discarded in some order: a
    /// carried history holds what `Proxiima.Goals.carriedHistory` names,
    /// a necessary condition that certifies no order of commits. A wait ended
    /// where a later version of its series changed the list, a clear
    /// included; a list never changed and every child never end. An ended
    /// wait is discarded when the waits still held and those that never end,
    /// each started strictly before its end in the before-facts, keep the
    /// heads rule together ([`admitted`]). In a written history the held
    /// wait that ended first always is: all it is judged with stood in the
    /// committed state its end found, and every committed state kept the rule
    /// (`Causa.Prerequisites.written_history_discards_every_end`,
    /// `Causa.Prerequisites.Reaches.mono`, `Causa.Prerequisites.DependsOn.mono`).
    /// So the history is refused when ended waits remain and a whole pass
    /// discards none; which are discarded first does not change the verdict.
    ///
    /// Waits that never end are judged only together with an ended one: this
    /// relies on [`super::prerequisites::owner_history_refusal`] judging the
    /// current heads first ([`super::prerequisites::owner_heads_refusal`]).
    fn ends_discard(&self, graph: &Graph) -> bool {
        let stands = self.stands();
        let mut held: Vec<bool> = stands.iter().map(|stand| stand.until.is_some()).collect();
        if !held.contains(&true) {
            return true;
        }
        let mut prev = vec![Vec::new(); graph.nodes];
        for &(from, to) in &graph.edges {
            prev[to].push(from);
        }
        // Ends taken in the order of the versions that end them: a hint only.
        let mut ends: Vec<usize> = (0..stands.len()).filter(|&i| held[i]).collect();
        ends.sort_by_key(|&i| stands[i].until);
        loop {
            let mut discarded = false;
            for &candidate in &ends {
                let Some(end) = stands[candidate].until.filter(|_| held[candidate]) else {
                    continue;
                };
                let mut before = reached(&prev, end);
                before[end] = false;
                let stood: Vec<&Stand<'a>> = stands
                    .iter()
                    .zip(&held)
                    .filter(|(stand, held)| (stand.until.is_none() || **held) && before[stand.from])
                    .map(|(stand, _)| stand)
                    .collect();
                if admitted(&stood) {
                    held[candidate] = false;
                    discarded = true;
                }
            }
            if !held.contains(&true) {
                return true;
            }
            if !discarded {
                return false;
            }
        }
    }
}

/// The nodes reached from `from` along `adjacent`, `from` included.
fn reached(adjacent: &[Vec<usize>], from: usize) -> Vec<bool> {
    let mut seen = vec![false; adjacent.len()];
    seen[from] = true;
    let mut stack = vec![from];
    while let Some(node) = stack.pop() {
        for &to in &adjacent[node] {
            if !seen[to] {
                seen[to] = true;
                stack.push(to);
            }
        }
    }
    seen
}

/// Whether edges that stood together keep the heads rule
/// (`Proxiima.Goals.prerequisiteRelationAdmitted`): no cycle through what
/// series wait on and their children, one pass over the strongly connected
/// components (`Causa.Prerequisites.admitted_prerequisites_close_no_cycle`),
/// and no series depending on its own descendant, which only a waiter with
/// children can (`Causa.Prerequisites.admitted_prerequisites_depend_on_no_descendant`).
fn admitted(stood: &[&Stand<'_>]) -> bool {
    let mut index: HashMap<(Uuid, Uuid), usize> = HashMap::new();
    let mut node = |key: (Uuid, Uuid)| {
        let next = index.len();
        *index.entry(key).or_insert(next)
    };
    let mut edges: Vec<(usize, usize)> = Vec::new();
    let mut onward: HashMap<(Uuid, Uuid), Vec<Uuid>> = HashMap::new();
    let mut kids: HashMap<(Uuid, Uuid), Vec<Uuid>> = HashMap::new();
    for stand in stood {
        let key = (stand.owner, stand.handle);
        let from = node(key);
        let to: &[Uuid] = match &stand.edge {
            Edge::Waits(list) => list,
            Edge::Child(kid) => {
                kids.entry(key).or_default().push(*kid);
                std::slice::from_ref(kid)
            }
        };
        for &to in to {
            edges.push((from, node((stand.owner, to))));
        }
        onward.entry(key).or_default().extend(to);
    }
    let component = components(index.len(), &edges);
    if edges
        .iter()
        .any(|&(from, to)| component[from] == component[to])
    {
        return false;
    }
    stood.iter().all(|stand| {
        let (Edge::Waits(list), Some(children)) =
            (stand.edge, kids.get(&(stand.owner, stand.handle)))
        else {
            return true;
        };
        closure(stand.owner, list, &onward).is_disjoint(&closure(stand.owner, children, &kids))
    })
}

/// `from` and every series `owner`'s `step` reaches from it.
fn closure(owner: Uuid, from: &[Uuid], step: &HashMap<(Uuid, Uuid), Vec<Uuid>>) -> HashSet<Uuid> {
    let mut seen: HashSet<Uuid> = from.iter().copied().collect();
    let mut stack = from.to_vec();
    while let Some(handle) = stack.pop() {
        for &to in step.get(&(owner, handle)).into_iter().flatten() {
            if seen.insert(to) {
                stack.push(to);
            }
        }
    }
    seen
}

/// Whether the version at `index` of the series at `range` read the list it
/// names: a recorded birth, or a recorded modify whose list differs from the
/// one it revised, which only a supplied list leaves.
fn declares(versions: &[Version], range: &Range<usize>, index: usize) -> bool {
    match versions[index].change.as_deref() {
        Some("set" | "decompose_child") => index == range.start,
        Some("modify") => {
            index > range.start
                && versions[index].prerequisite_handles != versions[index - 1].prerequisite_handles
        }
        _ => false,
    }
}

/// The strongly connected component of each of `nodes` under `edges`
/// (Tarjan's algorithm, without recursion).
fn components(nodes: usize, edges: &[(usize, usize)]) -> Vec<usize> {
    let mut next: Vec<Vec<usize>> = vec![Vec::new(); nodes];
    for &(from, to) in edges {
        next[from].push(to);
    }
    let unvisited = usize::MAX;
    let mut index = vec![unvisited; nodes];
    let mut low = vec![0; nodes];
    let mut on_stack = vec![false; nodes];
    let mut component = vec![unvisited; nodes];
    let mut stack = Vec::new();
    let mut counter = 0;
    let mut found = 0;
    for root in 0..nodes {
        if index[root] != unvisited {
            continue;
        }
        let mut walk = vec![(root, 0)];
        index[root] = counter;
        low[root] = counter;
        counter += 1;
        stack.push(root);
        on_stack[root] = true;
        while let Some(&(node, edge)) = walk.last() {
            if let Some(&to) = next[node].get(edge) {
                if let Some(top) = walk.last_mut() {
                    top.1 += 1;
                }
                if index[to] == unvisited {
                    index[to] = counter;
                    low[to] = counter;
                    counter += 1;
                    stack.push(to);
                    on_stack[to] = true;
                    walk.push((to, 0));
                } else if on_stack[to] {
                    low[node] = low[node].min(index[to]);
                }
                continue;
            }
            walk.pop();
            if let Some(&(parent, _)) = walk.last() {
                low[parent] = low[parent].min(low[node]);
            }
            if low[node] == index[node] {
                while let Some(member) = stack.pop() {
                    on_stack[member] = false;
                    component[member] = found;
                    if member == node {
                        break;
                    }
                }
                found += 1;
            }
        }
    }
    component
}

#[cfg(test)]
mod tests {
    use super::{Version, contradicted};
    use uuid::Uuid;

    const OWNER: Uuid = Uuid::from_u128(1);

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    /// The version `t` of series `series`, recording `change` and standing
    /// in `state`, related to nothing.
    fn version(series: u128, t: u128, change: &str, state: &str) -> Version {
        Version {
            owner_id: OWNER,
            handle: id(series),
            t: id(t),
            change: Some(change.to_owned()),
            state: state.to_owned(),
            parent_handle: None,
            follows_handle: None,
            prerequisite_handles: Vec::new(),
            dependency_t: Vec::new(),
        }
    }

    /// `version` written before changes were recorded.
    fn unrecorded(mut version: Version) -> Version {
        version.change = None;
        version
    }

    fn waiting(mut version: Version, on: &[u128]) -> Version {
        version.prerequisite_handles = on.iter().map(|n| id(*n)).collect();
        version
    }

    fn under(mut version: Version, parent: u128) -> Version {
        version.parent_handle = Some(id(parent));
        version
    }

    fn following(mut version: Version, series: u128) -> Version {
        version.follows_handle = Some(id(series));
        version
    }

    fn pinning(mut version: Version, t: u128) -> Version {
        version.dependency_t = vec![id(t)];
        version
    }

    /// `versions` sorted as the query returns them.
    fn judged(mut versions: Vec<Version>) -> bool {
        versions.sort_by_key(|version| (version.owner_id, version.handle, version.t));
        contradicted(&versions)
    }

    // B follows up A, so A was Achieved before B was set; A's edit and
    // achieve wait on B, so B existed before A was Achieved.
    #[test]
    fn a_follow_up_of_a_goal_that_waited_on_it_is_contradicted() {
        let a = |t, change, state| waiting(version(10, t, change, state), &[20]);
        let rows = vec![
            version(10, 1, "set", "Active"),
            a(2, "modify", "Active"),
            a(3, "achieve", "Achieved"),
            following(version(20, 4, "set", "Active"), 10),
        ];
        assert!(judged(rows.clone()), "the planted order");
        let unrelated: Vec<_> = rows
            .into_iter()
            .map(|mut version| {
                version.follows_handle = None;
                version
            })
            .collect();
        assert!(!judged(unrelated), "without the follow-up");
    }

    // C follows up A, B follows up C, and A's edit waits on B: three hops.
    #[test]
    fn a_chain_of_follow_ups_back_to_a_waiter_is_contradicted() {
        let rows = vec![
            version(10, 1, "set", "Active"),
            waiting(version(10, 2, "modify", "Active"), &[20]),
            waiting(version(10, 3, "achieve", "Achieved"), &[20]),
            following(version(30, 4, "set", "Active"), 10),
            following(version(30, 5, "achieve", "Achieved"), 10),
            following(version(20, 6, "set", "Active"), 30),
        ];
        assert!(judged(rows));
    }

    // X starts on Y, so Y was Achieved before; Y closed after its child C
    // was born, and C was born waiting on Z, which follows up X, Achieved
    // after its start. Only the start's own fact closes the chain. Y's close
    // records no change, so it orders no child before it.
    #[test]
    fn a_start_on_a_goal_achieved_after_it_is_contradicted() {
        let x = |t: u128, change: &str, state: &str| waiting(version(10, t, change, state), &[20]);
        let rows = |start: &str| {
            vec![
                x(1, "set", "Active"),
                x(2, start, "InProgress"),
                x(3, "achieve", "Achieved"),
                unrecorded(version(20, 4, "set", "Active")),
                unrecorded(version(20, 5, "achieve", "Achieved")),
                following(version(30, 6, "set", "Active"), 10),
                waiting(
                    under(version(40, 7, "decompose_child", "Active"), 20),
                    &[30],
                ),
            ]
        };
        assert!(judged(rows("start")), "a recorded start");
        assert!(!judged(rows("modify")), "the same state, no start");
    }

    // P is born waiting on its own child C.
    #[test]
    fn a_parent_born_waiting_on_its_child_is_contradicted() {
        let rows = vec![
            waiting(version(10, 1, "set", "Active"), &[20]),
            under(version(20, 2, "decompose_child", "Active"), 10),
        ];
        assert!(judged(rows));
    }

    // C was decomposed under P while P was open, but was born waiting on Z,
    // which follows up P, Achieved since. P's close records no change, so it
    // orders no child before it.
    #[test]
    fn a_child_born_under_a_closed_parent_is_contradicted() {
        let rows = |birth: &str| {
            vec![
                unrecorded(version(10, 1, "set", "Active")),
                unrecorded(version(10, 2, "achieve", "Achieved")),
                following(version(30, 3, "set", "Active"), 10),
                waiting(under(version(20, 4, birth, "Active"), 10), &[30]),
            ]
        };
        assert!(judged(rows("decompose_child")), "a recorded decomposition");
        assert!(
            !judged(rows("set")),
            "a birth that records no decomposition adds no open parent"
        );
    }

    // P's achieve came after its child C closed, but C's edit before its
    // achieve waits on Z, which follows up P.
    #[test]
    fn a_parent_closed_before_its_child_is_contradicted() {
        let rows = |close: &str| {
            vec![
                version(10, 1, "set", "Active"),
                version(10, 2, close, "Achieved"),
                following(version(30, 3, "set", "Active"), 10),
                under(version(20, 4, "decompose_child", "Active"), 10),
                waiting(under(version(20, 5, "modify", "Active"), 10), &[30]),
                waiting(under(version(20, 6, "achieve", "Achieved"), 10), &[30]),
            ]
        };
        assert!(judged(rows("achieve")), "a recorded achieve");
        assert!(
            !judged(rows("modify")),
            "a version that records no close orders no child before it"
        );
    }

    // A's achieve pins B's set, which follows up A.
    #[test]
    fn a_dependency_on_a_later_version_is_contradicted() {
        let rows = |pin: bool| {
            let achieve = version(10, 2, "achieve", "Achieved");
            vec![
                version(10, 1, "set", "Active"),
                if pin { pinning(achieve, 3) } else { achieve },
                following(version(20, 3, "set", "Active"), 10),
            ]
        };
        assert!(judged(rows(true)), "the pin");
        assert!(!judged(rows(false)), "no pin");
    }

    // P's achieve with its child C open: C closed before no version of P.
    #[test]
    fn a_close_over_an_open_child_is_contradicted() {
        let rows = |close: &str| {
            vec![
                version(10, 1, "set", "Active"),
                version(10, 2, close, "Achieved"),
                under(version(20, 3, "decompose_child", "Active"), 10),
            ]
        };
        assert!(judged(rows("achieve")), "a recorded achieve");
        assert!(judged(rows("abandon")), "a recorded abandon");
        assert!(!judged(rows("modify")), "no recorded close");
    }

    // Two children born waiting on each other, each edit since clearing its
    // list: a decomposition admits what its children wait on before it
    // writes any of them, so each named a sibling born before it.
    #[test]
    fn siblings_born_waiting_on_each_other_are_contradicted() {
        let child = |series, t, on| {
            waiting(
                under(version(series, t, "decompose_child", "Active"), 10),
                &[on],
            )
        };
        let edit = |series, t| under(version(series, t, "modify", "Active"), 10);
        let rows = |first_waits: bool| {
            vec![
                version(10, 1, "set", "Active"),
                if first_waits {
                    child(20, 2, 30)
                } else {
                    under(version(20, 2, "decompose_child", "Active"), 10)
                },
                child(30, 3, 20),
                edit(20, 4),
                edit(30, 5),
            ]
        };
        assert!(judged(rows(true)), "both born waiting");
        assert!(
            !judged(rows(false)),
            "a later sibling born waiting on an earlier one"
        );
    }

    // C is abandoned, then its parent P achieved, then B set following up
    // P and waiting on C. B read P Achieved no later than it read C, and C
    // was not Abandoned there, yet P's achieve came after C closed.
    #[test]
    fn a_set_waiting_on_a_goal_closed_before_its_follow_up_is_contradicted() {
        let rows = |follower: Version| {
            vec![
                version(10, 1, "set", "Active"),
                version(10, 4, "achieve", "Achieved"),
                under(version(20, 2, "decompose_child", "Active"), 10),
                under(version(20, 3, "abandon", "Abandoned"), 10),
                follower,
            ]
        };
        let set = || version(30, 5, "set", "Active");
        assert!(judged(rows(waiting(following(set(), 10), &[20]))), "both");
        assert!(!judged(rows(following(set(), 10))), "the follow-up alone");
        assert!(!judged(rows(waiting(set(), &[20]))), "the wait alone");
    }

    // B was set waiting on C before C was abandoned and its parent P
    // achieved; B's edits since carry the list or name C beside it, and a
    // later D follows up P, waiting on nothing closed.
    #[test]
    fn a_wait_that_became_blocked_is_not_contradicted() {
        let b = |t, change: &str, on: &[u128]| waiting(version(30, t, change, "Active"), on);
        let rows = vec![
            version(10, 1, "set", "Active"),
            under(version(20, 2, "decompose_child", "Active"), 10),
            b(3, "set", &[20]),
            under(version(20, 4, "abandon", "Abandoned"), 10),
            b(5, "modify", &[20]),
            b(6, "pause", &[20]),
            version(10, 7, "achieve", "Achieved"),
            following(version(40, 8, "set", "Active"), 10),
        ];
        assert!(!judged(rows));
    }

    // B, a recorded modify, adds D beside C after C was abandoned, then C's
    // parent P is achieved and D follows up P: the modify read C not
    // Abandoned after D's birth, which came after P's achieve, which came
    // after C closed.
    #[test]
    fn a_revised_list_naming_a_goal_abandoned_before_it_is_contradicted() {
        let rows = |on: &[u128]| {
            vec![
                version(10, 1, "set", "Active"),
                under(version(20, 2, "decompose_child", "Active"), 10),
                waiting(version(30, 3, "set", "Active"), &[20]),
                under(version(20, 4, "abandon", "Abandoned"), 10),
                version(10, 5, "achieve", "Achieved"),
                following(version(40, 6, "set", "Active"), 10),
                waiting(version(30, 7, "modify", "Active"), on),
            ]
        };
        assert!(judged(rows(&[20, 40])), "a revised list");
        assert!(!judged(rows(&[20])), "a carried list");
    }

    // P's achieve came after its child C was abandoned; B, set following
    // up P, was edited to wait on C. The edit read after B's set, so after
    // C's abandon.
    #[test]
    fn an_edit_waiting_on_a_goal_closed_before_its_series_is_contradicted() {
        let rows = |b: Version| {
            vec![
                version(10, 1, "set", "Active"),
                version(10, 4, "achieve", "Achieved"),
                under(version(20, 2, "decompose_child", "Active"), 10),
                under(version(20, 3, "abandon", "Abandoned"), 10),
                b,
                waiting(version(30, 6, "modify", "Active"), &[20]),
            ]
        };
        let b = || version(30, 5, "set", "Active");
        assert!(judged(rows(following(b(), 10))), "a follow-up of P");
        assert!(!judged(rows(b())), "B unordered against the closes");
    }

    // A born waiting on B; B edited to wait on A and achieved; C follows up
    // B; A edited to wait on C. When B's edit read, A's birth stood: its
    // edit came after C, after B's achieve.
    #[test]
    fn an_edit_closing_a_cycle_with_a_wait_in_force_is_contradicted() {
        let rows = |cleared: bool, c: Version| {
            let mut rows = vec![
                version(20, 1, "set", "Active"),
                waiting(version(10, 2, "set", "Active"), &[20]),
                waiting(version(20, 4, "modify", "Active"), &[10]),
                waiting(version(20, 5, "achieve", "Achieved"), &[10]),
                c,
                waiting(version(10, 7, "modify", "Active"), &[30]),
            ];
            if cleared {
                rows.push(version(10, 3, "modify", "Active"));
            }
            rows
        };
        let c = || version(30, 6, "set", "Active");
        assert!(judged(rows(false, following(c(), 20))), "the wait in force");
        assert!(
            !judged(rows(true, following(c(), 20))),
            "A's wait cleared before"
        );
        assert!(!judged(rows(false, c())), "A's edit unordered against B's");
    }

    // P decomposed into K waiting on Y, which was born waiting on P and
    // edited to wait on nothing once K was born (its edit pins K's birth):
    // when K's decomposition read, Y still waited on P, K's parent.
    #[test]
    fn a_child_closing_a_cycle_through_its_parent_is_contradicted() {
        let rows = |pin: bool| {
            let clear = version(20, 5, "modify", "Active");
            vec![
                version(10, 1, "set", "Active"),
                waiting(version(20, 2, "set", "Active"), &[10]),
                waiting(
                    under(version(30, 3, "decompose_child", "Active"), 10),
                    &[20],
                ),
                if pin { pinning(clear, 3) } else { clear },
            ]
        };
        assert!(judged(rows(true)), "Y's wait in force");
        assert!(!judged(rows(false)), "Y's edit unordered against K");
    }

    // S decomposed into K; Y born waiting on K; S edited to wait on Y, then
    // Y edited to wait on nothing, pinning S's edit: when S's edit read, it
    // depended through Y on its own child.
    #[test]
    fn an_edit_depending_on_its_descendant_in_force_is_contradicted() {
        let rows = |pin: bool| {
            let clear = version(30, 5, "modify", "Active");
            vec![
                version(10, 1, "set", "Active"),
                under(version(20, 2, "decompose_child", "Active"), 10),
                waiting(version(30, 3, "set", "Active"), &[20]),
                waiting(version(10, 4, "modify", "Active"), &[30]),
                if pin { pinning(clear, 4) } else { clear },
            ]
        };
        assert!(judged(rows(true)), "Y's wait in force");
        assert!(!judged(rows(false)), "Y's edit unordered against S's");
    }

    /// `version` pinning every version in `ts`.
    fn pins(mut version: Version, ts: &[u128]) -> Version {
        version.dependency_t = ts.iter().map(|n| id(*n)).collect();
        version
    }

    // A edited to wait on B and B edited to wait on A, in no order between
    // them; C set pinning both edits; each then edited to wait on C. Both
    // waits stood when C was set, whichever came first. A's paused version
    // between carries its list.
    #[test]
    fn waits_that_stood_together_in_a_cycle_are_contradicted() {
        let rows = |c: Version, b_wait: &[u128]| {
            vec![
                version(10, 1, "set", "Active"),
                waiting(version(10, 3, "modify", "Active"), &[20]),
                waiting(version(10, 4, "pause", "Paused"), &[20]),
                waiting(version(10, 8, "resume", "Active"), &[20]),
                waiting(version(10, 9, "modify", "Active"), &[30]),
                version(20, 2, "set", "Active"),
                waiting(version(20, 5, "modify", "Active"), b_wait),
                waiting(version(20, 10, "modify", "Active"), &[30]),
                c,
            ]
        };
        let c = |ts: &[u128]| pins(version(30, 7, "set", "Active"), ts);
        assert!(judged(rows(c(&[4, 5]), &[10])), "pinned past both edits");
        assert!(
            !judged(rows(c(&[4]), &[10])),
            "B's edit unordered against C"
        );
        assert!(!judged(rows(c(&[]), &[10])), "no instant shared");
        assert!(!judged(rows(c(&[4, 5]), &[])), "no cycle");
    }

    // A waits on B, B on E, E on A, each from an edit before D, which pins
    // all three, and each edited to wait on D since.
    #[test]
    fn a_longer_cycle_that_stood_together_is_contradicted() {
        let rows = |pinned: &[u128]| {
            let mut rows = vec![pins(version(40, 7, "set", "Active"), pinned)];
            for (series, waits_on, t) in [(10, 20, 1), (20, 50, 2), (50, 10, 3)] {
                rows.push(version(series, t, "set", "Active"));
                rows.push(waiting(
                    version(series, t + 3, "modify", "Active"),
                    &[waits_on],
                ));
                rows.push(waiting(version(series, t + 10, "modify", "Active"), &[40]));
            }
            rows
        };
        assert!(judged(rows(&[4, 5, 6])), "all three stood at D");
        assert!(!judged(rows(&[4, 5])), "one edit unordered against D");
    }

    // A was set waiting on B and edited to wait on nothing; B was edited
    // to wait on A since. The two lists never stood together.
    #[test]
    fn superseded_waits_are_not_combined() {
        let rows = vec![
            waiting(version(10, 1, "set", "Active"), &[20]),
            version(10, 3, "modify", "Active"),
            version(20, 2, "set", "Active"),
            waiting(version(20, 4, "modify", "Active"), &[10]),
            waiting(version(20, 5, "achieve", "Achieved"), &[10]),
        ];
        assert!(!judged(rows));
    }

    // A follows up B of another owner: the order reads each owner's names
    // among its own series only.
    #[test]
    fn another_owners_series_orders_nothing() {
        let mut other = version(20, 4, "set", "Active");
        other.owner_id = id(2);
        let rows = vec![
            version(10, 1, "set", "Active"),
            waiting(version(10, 2, "modify", "Active"), &[20]),
            waiting(version(10, 3, "achieve", "Achieved"), &[20]),
            following(other, 10),
        ];
        assert!(!judged(rows));
    }

    // A edited to wait on B and B on A; C pins A's edit and D B's; A then
    // waits on D, and B on C when `cross`. Each edit came before the other's
    // replacement, so neither wait could have ended first, though no version
    // stood inside both. Without the second cross the history is legal
    // (B1, B2, A1, C, D, A2).
    #[test]
    fn waits_crossed_past_each_others_ends_are_contradicted() {
        let rows = |cross: bool| {
            vec![
                version(10, 1, "set", "Active"),
                version(20, 2, "set", "Active"),
                waiting(version(10, 3, "modify", "Active"), &[20]),
                waiting(version(20, 4, "modify", "Active"), &[10]),
                pins(version(30, 5, "set", "Active"), &[3]),
                pins(version(40, 6, "set", "Active"), &[4]),
                waiting(version(10, 7, "modify", "Active"), &[40]),
                waiting(
                    version(20, 8, "modify", "Active"),
                    if cross { &[30] } else { &[] },
                ),
            ]
        };
        assert!(judged(rows(true)), "crossed");
        assert!(!judged(rows(false)), "one cross dropped");
    }

    /// Four series: X1 and X3 wait on each other for a stretch, X2 and X4
    /// likewise. A set pinning the start of one stretch is waited on by the
    /// edit that ends a neighbour's, forcing each stretch to overlap its
    /// neighbours on the ring 1-2-3-4-1, or on the path 1-2-3-4.
    fn ring_of_four(ring: bool) -> Vec<Version> {
        let x = |v: u128| 100 * v;
        let start = |v: u128| 10 + v;
        let opposite = |v: u128| (v + 1) % 4 + 1;
        let mut neighbours = vec![(1, 2), (2, 3), (3, 4)];
        if ring {
            neighbours.push((4, 1));
        }
        let mut rows = Vec::new();
        for v in 1..=4u128 {
            rows.push(version(x(v), v, "set", "Active"));
            rows.push(waiting(
                version(x(v), start(v), "modify", "Active"),
                &[x(opposite(v))],
            ));
            let mut ends_on = Vec::new();
            for &(a, b) in &neighbours {
                for (from, to) in [(a, b), (b, a)] {
                    if to == v {
                        let z = 1000 + 10 * from + to;
                        rows.push(pins(
                            version(z, 20 + 10 * from + to, "set", "Active"),
                            &[start(from)],
                        ));
                        ends_on.push(z);
                    }
                }
            }
            rows.push(waiting(
                version(x(v), 100 + v, "modify", "Active"),
                &ends_on,
            ));
        }
        rows
    }

    // Around a ring, in every order X1 and X3 or X2 and X4 wait on each
    // other at once, though which pair depends on the order; opened into a
    // path, the ends can go first.
    #[test]
    fn a_ring_of_forced_overlaps_is_contradicted_and_a_path_is_not() {
        assert!(judged(ring_of_four(true)), "ring");
        assert!(!judged(ring_of_four(false)), "path");
    }

    // A waits on B until an edit waiting on Z, which pins B's edit waiting
    // on A for good: A's wait cannot have ended before B's began.
    #[test]
    fn an_ended_wait_against_one_that_never_ends_is_contradicted() {
        let rows = |pinned: &[u128]| {
            vec![
                version(10, 1, "set", "Active"),
                version(20, 2, "set", "Active"),
                waiting(version(10, 3, "modify", "Active"), &[20]),
                waiting(version(20, 4, "modify", "Active"), &[10]),
                pins(version(30, 5, "set", "Active"), pinned),
                waiting(version(10, 6, "modify", "Active"), &[30]),
            ]
        };
        assert!(judged(rows(&[4])), "B's wait began before A's ended");
        assert!(!judged(rows(&[])), "A's wait may have ended first");
    }

    // A waited on B and cleared its list; B waits on A since Z, which pins
    // the clear: the clear ends A's wait.
    #[test]
    fn a_clear_lets_a_later_opposite_wait_pass() {
        let rows = vec![
            version(10, 1, "set", "Active"),
            version(20, 2, "set", "Active"),
            waiting(version(10, 3, "modify", "Active"), &[20]),
            version(10, 4, "modify", "Active"),
            pins(version(30, 5, "set", "Active"), &[4]),
            waiting(version(20, 6, "modify", "Active"), &[10, 30]),
        ];
        assert!(!judged(rows));
    }

    // The crossed waits, A's carried through a pause and a resume, which C
    // pins: a carry keeps the wait standing. Had A's edit at the pause's
    // place cleared the list, A's wait could have ended first.
    #[test]
    fn a_wait_carried_through_a_pause_still_stands() {
        let rows = |cleared: bool| {
            let between = |t: u128, change: &str, state: &str| {
                let version = version(10, t, change, state);
                if cleared {
                    version
                } else {
                    waiting(version, &[20])
                }
            };
            vec![
                version(10, 1, "set", "Active"),
                version(20, 2, "set", "Active"),
                waiting(version(10, 3, "modify", "Active"), &[20]),
                if cleared {
                    between(4, "modify", "Active")
                } else {
                    between(4, "pause", "Paused")
                },
                between(5, "resume", "Active"),
                waiting(version(20, 6, "modify", "Active"), &[10]),
                pins(version(30, 7, "set", "Active"), &[5]),
                pins(version(40, 8, "set", "Active"), &[6]),
                waiting(version(10, 9, "modify", "Active"), &[40]),
                waiting(version(20, 10, "modify", "Active"), &[30]),
            ]
        };
        assert!(judged(rows(false)), "carried");
        assert!(!judged(rows(true)), "cleared before");
    }

    // P has child K; P waits on Y and Y on K, each edit before the other's
    // replacement: P depends on its own child in every order, through no
    // cycle. Without the second cross P's wait could have ended first.
    #[test]
    fn crossed_waits_that_reach_a_descendant_are_contradicted() {
        let rows = |cross: bool| {
            vec![
                version(10, 1, "set", "Active"),
                under(version(20, 2, "decompose_child", "Active"), 10),
                version(30, 3, "set", "Active"),
                waiting(version(10, 4, "modify", "Active"), &[30]),
                waiting(version(30, 5, "modify", "Active"), &[20]),
                pins(version(40, 6, "set", "Active"), &[4]),
                pins(version(50, 7, "set", "Active"), &[5]),
                waiting(version(30, 8, "modify", "Active"), &[40]),
                waiting(
                    version(10, 9, "modify", "Active"),
                    if cross { &[50] } else { &[] },
                ),
            ]
        };
        assert!(judged(rows(true)), "crossed");
        assert!(!judged(rows(false)), "one cross dropped");
    }

    // A's wait on B ends where A starts waiting on C and Z; C's wait on A
    // ended before (Z pins its clear). An end is judged with what started
    // strictly before it, not with the list that replaces it there.
    #[test]
    fn a_replacement_is_judged_from_its_own_start() {
        let rows = vec![
            version(10, 1, "set", "Active"),
            version(20, 2, "set", "Active"),
            version(30, 3, "set", "Active"),
            waiting(version(30, 4, "modify", "Active"), &[10]),
            version(30, 5, "modify", "Active"),
            pins(version(40, 6, "set", "Active"), &[5]),
            waiting(version(10, 7, "modify", "Active"), &[20]),
            waiting(version(10, 8, "modify", "Active"), &[30, 40]),
            version(10, 9, "modify", "Active"),
        ];
        assert!(!judged(rows));
    }

    // The known limit, accepted: A waits on B and C, B and C on A, one
    // stretch each, and pins force only start A before end B, start B
    // before end C and start C before end A. A's stretch must miss both
    // others, which those facts make impossible, yet once the others are
    // discarded each end alone looks safe (`Proxiima.Goals.carriedHistory`:
    // a necessary condition).
    #[test]
    fn three_intervals_each_safe_alone_pass_as_the_known_limit() {
        let rows = vec![
            version(100, 1, "set", "Active"),
            version(200, 2, "set", "Active"),
            version(300, 3, "set", "Active"),
            waiting(version(100, 11, "modify", "Active"), &[200, 300]),
            waiting(version(200, 12, "modify", "Active"), &[100]),
            waiting(version(300, 13, "modify", "Active"), &[100]),
            pins(version(1001, 21, "set", "Active"), &[11]),
            pins(version(1002, 22, "set", "Active"), &[12]),
            pins(version(1003, 23, "set", "Active"), &[13]),
            waiting(version(200, 31, "modify", "Active"), &[1001]),
            waiting(version(300, 32, "modify", "Active"), &[1002]),
            waiting(version(100, 33, "modify", "Active"), &[1003]),
        ];
        assert!(!judged(rows));
    }
}
