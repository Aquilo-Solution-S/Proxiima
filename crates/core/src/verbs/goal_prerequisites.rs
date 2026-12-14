//! The Goal series a Goal waits on before it starts, and whether they let it
//! start now: `Proxiima.Goals.prerequisiteRevision` and
//! `Proxiima.Goals.Readiness`.
//!
//! A prerequisite is a stable series handle of the Goal's own owner. It is
//! not the parent a decomposition names (`parent_handle`), not an exact Goal
//! version in `dependencies`, and no follow-up, work binding or memory
//! ground: it gates `start` and nothing else. Readiness is read from the
//! prerequisites' current heads and is kept apart from the Goal's own
//! lifecycle state.

use crate::goal_collaboration::GoalHandle;
use crate::verbs::goal_write::GoalState;
use crate::{GoalChangeKind, ProtocolError};

/// The prerequisites one Goal version holds: each series once, in the order
/// they were declared. [`Self::new`] is the only way in.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(transparent)]
pub struct GoalPrerequisites(Vec<GoalHandle>);

impl GoalPrerequisites {
    /// # Errors
    ///
    /// `InvalidArgument` (field `prerequisites`) when a series is named twice.
    pub fn new(handles: Vec<GoalHandle>) -> Result<Self, ProtocolError> {
        let mut seen = std::collections::HashSet::with_capacity(handles.len());
        if handles.iter().any(|handle| !seen.insert(*handle)) {
            return Err(ProtocolError::invalid_argument(
                "prerequisites",
                "duplicate goal prerequisite",
            ));
        }
        Ok(Self(handles))
    }

    #[must_use]
    pub fn handles(&self) -> &[GoalHandle] {
        &self.0
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The prerequisites of the version `change` writes, from what its
    /// request declared (`None` when it supplied no list) and the prior
    /// version's: `Proxiima.Goals.prerequisiteRevision`.
    #[must_use]
    pub fn revise(change: GoalChangeKind, declared: Option<Self>, prior: &Self) -> Self {
        match change {
            GoalChangeKind::Set | GoalChangeKind::DecomposeChild => declared.unwrap_or_default(),
            GoalChangeKind::Modify => declared.unwrap_or_else(|| prior.clone()),
            GoalChangeKind::Start
            | GoalChangeKind::Release
            | GoalChangeKind::Pause
            | GoalChangeKind::Resume
            | GoalChangeKind::Achieve
            | GoalChangeKind::Abandon => prior.clone(),
        }
    }
}

impl<'de> serde::Deserialize<'de> for GoalPrerequisites {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Self::new(Vec::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

/// Whether a Goal's prerequisites let it start, apart from its lifecycle
/// state: `Proxiima.Goals.Readiness`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum GoalReadiness {
    /// Every prerequisite is Achieved, or none is declared.
    Ready,
    /// A prerequisite is still Active, `InProgress` or Paused.
    Waiting,
    /// A prerequisite is Abandoned, gone or unreadable: only a revision that
    /// removes or replaces it lets the Goal start.
    Blocked,
}

impl GoalReadiness {
    /// What one prerequisite's current head contributes; `None` is a series
    /// that is gone, of another owner, or that the reader cannot read:
    /// `Proxiima.Goals.prerequisiteReadiness` over
    /// `Proxiima.Goals.PrerequisiteHead`.
    #[must_use]
    pub const fn of_head(head: Option<GoalState>) -> Self {
        match head {
            Some(GoalState::Achieved) => Self::Ready,
            Some(GoalState::Active | GoalState::InProgress | GoalState::Paused) => Self::Waiting,
            Some(GoalState::Abandoned) | None => Self::Blocked,
        }
    }

    /// All-of readiness of two parts: `Proxiima.Goals.combineReadiness`.
    #[must_use]
    pub const fn and(self, other: Self) -> Self {
        match (self, other) {
            (Self::Blocked, _) | (_, Self::Blocked) => Self::Blocked,
            (Self::Waiting, _) | (_, Self::Waiting) => Self::Waiting,
            (Self::Ready, Self::Ready) => Self::Ready,
        }
    }

    /// The readiness of a Goal whose prerequisites' current heads are
    /// `heads`, in any order; none is ready.
    #[must_use]
    pub fn of_heads(heads: impl IntoIterator<Item = Option<GoalState>>) -> Self {
        heads.into_iter().fold(Self::Ready, |readiness, head| {
            readiness.and(Self::of_head(head))
        })
    }

    /// Whether a start may proceed: only when every prerequisite is achieved
    /// (`Proxiima.Goals.startAdmitted`).
    #[must_use]
    pub const fn admits_start(self) -> bool {
        matches!(self, Self::Ready)
    }

    /// The label Goal reads carry: `Proxiima.Goals.readinessLabel`.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Ready => "Ready",
            Self::Waiting => "Waiting",
            Self::Blocked => "Blocked",
        }
    }
}

impl std::fmt::Display for GoalReadiness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// A Goal series' current head as a host's task admission reads it on the
/// transaction that admits the task: its version, its lifecycle state and its
/// readiness, which only together say whether work on it may start
/// (`Proxiima.Goals.startAdmitted`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GoalHeadReadiness {
    pub head: crate::GoalId,
    pub state: GoalState,
    pub readiness: GoalReadiness,
}

/// Whether a declaration may name a series whose current head is `head`:
/// open or Achieved, never Abandoned, gone or unreadable
/// (`Proxiima.Goals.prerequisiteDeclarable`).
#[must_use]
pub const fn prerequisite_declarable(head: Option<GoalState>) -> bool {
    match head {
        Some(
            GoalState::Active | GoalState::InProgress | GoalState::Paused | GoalState::Achieved,
        ) => true,
        Some(GoalState::Abandoned) | None => false,
    }
}

/// How a declaration's prerequisites stand to the Goal that would wait on
/// them, read from the owner's current heads; the first that holds of own,
/// descendant and reaching the waiter (`Proxiima.Goals.PrerequisiteRelation`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrerequisiteRelation {
    /// A prerequisite names the Goal's own series.
    Own,
    /// A prerequisite is a descendant of the Goal through decomposition,
    /// which already orders it; a direct child or a deeper one alike.
    Descendant,
    /// A prerequisite reaches the Goal through what each series waits on:
    /// its prerequisites and its children. An ancestor reaches it through
    /// its children.
    ReachesWaiter,
    Unrelated,
}

impl PrerequisiteRelation {
    /// Why a declaration standing so is refused, or `None` when it is
    /// admitted (`Proxiima.Goals.prerequisiteRelationAdmitted`); an admitted
    /// one closes no cycle (`Causa.Prerequisites.admitted_prerequisites_close_no_cycle`).
    #[must_use]
    pub const fn refusal(self) -> Option<PrerequisiteRefusal> {
        match self {
            Self::Own => Some(PrerequisiteRefusal::OwnSeries),
            Self::Descendant => Some(PrerequisiteRefusal::Descendant),
            Self::ReachesWaiter => Some(PrerequisiteRefusal::Cycle),
            Self::Unrelated => None,
        }
    }
}

/// Why storage refuses a prerequisite declaration. The messages name no
/// series and count none, so a refusal says nothing of a Goal the writer
/// could not otherwise read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PrerequisiteRefusal {
    #[error("a goal cannot be its own prerequisite")]
    OwnSeries,
    /// A declared series is Abandoned, gone or unreadable
    /// (`Proxiima.Goals.prerequisiteDeclarable`).
    #[error(
        "a goal prerequisite must name an open or achieved goal series of the same space \
         by its series handle"
    )]
    NotDeclarable,
    #[error("a goal cannot wait on its own descendant")]
    Descendant,
    #[error("goal prerequisites would close a cycle through prerequisites and decomposition")]
    Cycle,
    /// A start whose prerequisites are not all achieved
    /// (`Proxiima.Goals.startAdmitted`).
    #[error("goal prerequisites are not achieved")]
    NotReady,
}

#[cfg(test)]
mod tests {
    use super::{GoalPrerequisites, GoalReadiness, PrerequisiteRelation, prerequisite_declarable};
    use crate::goal_collaboration::GoalHandle;
    use crate::verbs::goal_write::GoalState;
    use crate::{GoalChangeKind, PendingWork};

    fn vectors(name: &str) -> Vec<serde_json::Value> {
        let all: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/ledger_vectors.json"))
                .expect("ledger vectors are valid JSON");
        serde_json::from_value(all[name].clone()).expect("the ledger emits the declaration")
    }

    #[derive(Debug, Clone, Copy, serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    enum Head {
        State([GoalState; 1]),
        Unreadable,
    }

    impl Head {
        const fn head(self) -> Option<GoalState> {
            match self {
                Self::State([state]) => Some(state),
                Self::Unreadable => None,
            }
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    enum Readiness {
        Ready,
        Waiting,
        Blocked,
    }

    impl Readiness {
        const fn readiness(self) -> GoalReadiness {
            match self {
                Self::Ready => GoalReadiness::Ready,
                Self::Waiting => GoalReadiness::Waiting,
                Self::Blocked => GoalReadiness::Blocked,
            }
        }
    }

    fn handle(n: u128) -> GoalHandle {
        GoalHandle::new(uuid::Uuid::from_u128(n))
    }

    // `Proxiima.Goals.prerequisiteReadiness`.
    #[test]
    fn a_head_contributes_what_the_ledger_says() {
        let rows = vectors("Proxiima.Goals.prerequisiteReadiness");
        assert_eq!(rows.len(), 6, "five states and an unreadable head");
        for row in rows {
            let [head]: [Head; 1] = serde_json::from_value(row["in"].clone()).expect("input");
            let out: Readiness = serde_json::from_value(row["out"].clone()).expect("output");
            assert_eq!(
                GoalReadiness::of_head(head.head()),
                out.readiness(),
                "{head:?}"
            );
        }
    }

    // `Proxiima.Goals.combineReadiness`.
    #[test]
    fn parts_combine_as_the_ledger_says() {
        let rows = vectors("Proxiima.Goals.combineReadiness");
        assert_eq!(rows.len(), 9);
        for row in rows {
            let [left, right]: [Readiness; 2] =
                serde_json::from_value(row["in"].clone()).expect("input");
            let out: Readiness = serde_json::from_value(row["out"].clone()).expect("output");
            assert_eq!(left.readiness().and(right.readiness()), out.readiness());
        }
    }

    // `Proxiima.Goals.startAdmitted` and `Proxiima.Goals.readinessLabel`.
    #[test]
    fn start_and_labels_follow_the_ledger() {
        for row in vectors("Proxiima.Goals.startAdmitted") {
            let [readiness]: [Readiness; 1] =
                serde_json::from_value(row["in"].clone()).expect("input");
            assert_eq!(
                serde_json::Value::Bool(readiness.readiness().admits_start()),
                row["out"]
            );
        }
        for row in vectors("Proxiima.Goals.readinessLabel") {
            let [readiness]: [Readiness; 1] =
                serde_json::from_value(row["in"].clone()).expect("input");
            assert_eq!(readiness.readiness().label(), row["out"]);
        }
    }

    // `Proxiima.Goals.prerequisiteDeclarable`.
    #[test]
    fn only_open_or_achieved_heads_are_declarable() {
        let rows = vectors("Proxiima.Goals.prerequisiteDeclarable");
        assert_eq!(rows.len(), 6);
        for row in rows {
            let [head]: [Head; 1] = serde_json::from_value(row["in"].clone()).expect("input");
            assert_eq!(
                serde_json::Value::Bool(prerequisite_declarable(head.head())),
                row["out"],
                "{head:?}"
            );
        }
    }

    // `Proxiima.Goals.prerequisiteRelationAdmitted`.
    #[test]
    fn only_an_unrelated_prerequisite_is_admitted() {
        #[derive(Debug, Clone, Copy, serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        enum Relation {
            Own,
            Descendant,
            ReachesWaiter,
            Unrelated,
        }
        let rows = vectors("Proxiima.Goals.prerequisiteRelationAdmitted");
        assert_eq!(rows.len(), 4);
        for row in rows {
            let [relation]: [Relation; 1] =
                serde_json::from_value(row["in"].clone()).expect("input");
            let relation = match relation {
                Relation::Own => PrerequisiteRelation::Own,
                Relation::Descendant => PrerequisiteRelation::Descendant,
                Relation::ReachesWaiter => PrerequisiteRelation::ReachesWaiter,
                Relation::Unrelated => PrerequisiteRelation::Unrelated,
            };
            assert_eq!(
                serde_json::Value::Bool(relation.refusal().is_none()),
                row["out"],
                "{relation:?}"
            );
        }
    }

    // `Proxiima.Goals.abandoned_prerequisite_never_starts`: all-of over
    // heads, whatever the others are.
    #[test]
    fn readiness_is_all_of_and_only_achieved_satisfies() {
        use GoalState::{Abandoned, Achieved, Active, InProgress, Paused};
        assert_eq!(GoalReadiness::of_heads([]), GoalReadiness::Ready);
        assert_eq!(
            GoalReadiness::of_heads([Some(Achieved), Some(Achieved)]),
            GoalReadiness::Ready
        );
        for open in [Active, InProgress, Paused] {
            assert_eq!(
                GoalReadiness::of_heads([Some(Achieved), Some(open)]),
                GoalReadiness::Waiting
            );
        }
        for blocking in [Some(Abandoned), None] {
            assert_eq!(
                GoalReadiness::of_heads([Some(Active), blocking, Some(Achieved)]),
                GoalReadiness::Blocked
            );
            assert!(!GoalReadiness::of_heads([blocking]).admits_start());
        }
    }

    // `Proxiima.Goals.prerequisiteRevision`.
    #[test]
    fn a_version_declares_or_carries_as_the_ledger_says() {
        #[derive(Debug, Clone, Copy, serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        enum Event {
            Set,
            Decompose,
            Modify,
            Start,
            Release,
            // Revision does not depend on what a pause does with its work.
            Pause(#[allow(dead_code)] [PendingWork; 1]),
            Resume,
            Achieve,
            Abandon,
        }
        #[derive(Debug, Clone, Copy, serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        enum Field {
            Carry,
            Replace,
        }
        let prior = GoalPrerequisites::new(vec![handle(1), handle(2)]).expect("prior");
        let declared = GoalPrerequisites::new(vec![handle(3)]).expect("declared");
        let rows = vectors("Proxiima.Goals.prerequisiteRevision");
        assert_eq!(rows.len(), 20, "ten events, each with and without a list");
        for row in rows {
            let (event, supplied): (Event, bool) =
                serde_json::from_value(row["in"].clone()).expect("input");
            let field: Field = serde_json::from_value(row["out"].clone()).expect("output");
            let change = match event {
                Event::Set => GoalChangeKind::Set,
                Event::Decompose => GoalChangeKind::DecomposeChild,
                Event::Modify => GoalChangeKind::Modify,
                Event::Start => GoalChangeKind::Start,
                Event::Release => GoalChangeKind::Release,
                Event::Pause(_) => GoalChangeKind::Pause,
                Event::Resume => GoalChangeKind::Resume,
                Event::Achieve => GoalChangeKind::Achieve,
                Event::Abandon => GoalChangeKind::Abandon,
            };
            let request = supplied.then(|| declared.clone());
            let expected = match field {
                Field::Replace => request.clone().unwrap_or_default(),
                Field::Carry => prior.clone(),
            };
            assert_eq!(
                GoalPrerequisites::revise(change, request, &prior),
                expected,
                "{event:?} supplied={supplied}"
            );
        }
        // An explicit empty list on modify clears; an omitted one keeps.
        assert!(
            GoalPrerequisites::revise(
                GoalChangeKind::Modify,
                Some(GoalPrerequisites::default()),
                &prior
            )
            .is_empty()
        );
    }

    #[test]
    fn a_series_is_named_once_however_it_arrives() {
        assert!(GoalPrerequisites::new(vec![handle(1), handle(1)]).is_err());
        let wire = serde_json::json!([handle(1).into_inner(), handle(1).into_inner()]);
        assert!(serde_json::from_value::<GoalPrerequisites>(wire).is_err());
        let ordered = GoalPrerequisites::new(vec![handle(2), handle(1)]).expect("distinct");
        assert_eq!(ordered.handles(), &[handle(2), handle(1)]);
    }
}
