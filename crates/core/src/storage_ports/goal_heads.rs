//! Moves of a Goal series' current head, as a host's goal-head port
//! receives them in the transaction that makes them
//! (`Proxiima.Goals.headPortCalled`).
//!
//! A move carries identity and lifecycle state only: no title, prompt,
//! evidence, note or pause reason crosses this boundary.

use crate::goal_collaboration::GoalHandle;
use crate::verbs::goal_write::GoalState;
use crate::{GoalId, GoalRevisionChange, OwnerId, PendingWork};

/// A Goal version as its series' current head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GoalHeadVersion {
    pub goal: GoalId,
    pub state: GoalState,
}

/// What an ordinary Goal write did, without its text: a pause keeps only
/// what it does with queued work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoalHeadChange {
    Set,
    DecomposeChild,
    Modify,
    Start,
    Release,
    Pause { pending: PendingWork },
    Resume,
    Achieve,
    Abandon,
}

impl GoalHeadChange {
    /// The change a version records, without its pause reason or note;
    /// none for a version that records no change.
    #[must_use]
    pub const fn from_recorded(record: &GoalRevisionChange) -> Option<Self> {
        Some(match record {
            GoalRevisionChange::Unrecorded => return None,
            GoalRevisionChange::Set => Self::Set,
            GoalRevisionChange::DecomposeChild => Self::DecomposeChild,
            GoalRevisionChange::Modify => Self::Modify,
            GoalRevisionChange::Start => Self::Start,
            GoalRevisionChange::Release => Self::Release,
            GoalRevisionChange::Pause { pending, .. } => Self::Pause { pending: *pending },
            GoalRevisionChange::Resume => Self::Resume,
            GoalRevisionChange::Achieve { .. } => Self::Achieve,
            GoalRevisionChange::Abandon { .. } => Self::Abandon,
        })
    }
}

/// Why a head moved (`Proxiima.Goals.HeadCause`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoalHeadCause {
    /// An ordinary Goal write, native or direct.
    Write(GoalHeadChange),
    /// An owner import brought the series in.
    Import,
    /// A schema evolution replaced the head, started a target series or
    /// retired a source series.
    Evolution,
    /// An erase removed the series: an erase takes every version of a
    /// series it selects.
    Erasure,
}

impl GoalHeadCause {
    /// Whether a move of this cause may name a prior and a current head
    /// (`Proxiima.Goals.headMoveShape`).
    #[must_use]
    pub const fn admits(self, prior: bool, current: bool) -> bool {
        match self {
            Self::Write(GoalHeadChange::Set | GoalHeadChange::DecomposeChild) | Self::Import => {
                !prior && current
            }
            Self::Write(
                GoalHeadChange::Modify
                | GoalHeadChange::Start
                | GoalHeadChange::Release
                | GoalHeadChange::Pause { .. }
                | GoalHeadChange::Resume
                | GoalHeadChange::Achieve
                | GoalHeadChange::Abandon,
            ) => prior && current,
            Self::Evolution => prior || current,
            Self::Erasure => prior && !current,
        }
    }
}

/// A move that `Proxiima.Goals.headMoveShape` refuses, or one that names
/// the same head on both sides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("a {cause:?} head move cannot name prior {prior} and current {current}")]
pub struct GoalHeadMoveShapeError {
    pub cause: GoalHeadCause,
    pub prior: bool,
    pub current: bool,
}

/// One move of one Goal series' current head. Storage builds it; a host
/// reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct GoalHeadMove {
    pub owner: OwnerId,
    pub series: GoalHandle,
    /// The head before the move; `None` when the move starts the series.
    pub prior: Option<GoalHeadVersion>,
    /// The head after the move; `None` when the move removes the series.
    pub current: Option<GoalHeadVersion>,
    pub cause: GoalHeadCause,
}

impl GoalHeadMove {
    /// A move the ledger admits for `cause`.
    ///
    /// # Errors
    ///
    /// [`GoalHeadMoveShapeError`] for a shape `Proxiima.Goals.headMoveShape`
    /// refuses, or for a prior equal to the current head, which moves nothing.
    pub fn new(
        owner: OwnerId,
        series: GoalHandle,
        prior: Option<GoalHeadVersion>,
        current: Option<GoalHeadVersion>,
        cause: GoalHeadCause,
    ) -> Result<Self, GoalHeadMoveShapeError> {
        if !cause.admits(prior.is_some(), current.is_some()) || prior == current {
            return Err(GoalHeadMoveShapeError {
                cause,
                prior: prior.is_some(),
                current: current.is_some(),
            });
        }
        Ok(Self {
            owner,
            series,
            prior,
            current,
            cause,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{GoalHeadCause, GoalHeadChange, GoalHeadMove, GoalHeadVersion};
    use crate::goal_collaboration::GoalHandle;
    use crate::verbs::goal_write::GoalState;
    use crate::{GoalId, OwnerId, PendingWork};

    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    enum Event {
        Set,
        Decompose,
        Modify,
        Start,
        Release,
        Pause([PendingWork; 1]),
        Resume,
        Achieve,
        Abandon,
    }

    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    enum Cause {
        Write([Event; 1]),
        Import,
        Evolution,
        Erasure,
    }

    impl From<Cause> for GoalHeadCause {
        fn from(cause: Cause) -> Self {
            match cause {
                Cause::Write([event]) => Self::Write(match event {
                    Event::Set => GoalHeadChange::Set,
                    Event::Decompose => GoalHeadChange::DecomposeChild,
                    Event::Modify => GoalHeadChange::Modify,
                    Event::Start => GoalHeadChange::Start,
                    Event::Release => GoalHeadChange::Release,
                    Event::Pause([pending]) => GoalHeadChange::Pause { pending },
                    Event::Resume => GoalHeadChange::Resume,
                    Event::Achieve => GoalHeadChange::Achieve,
                    Event::Abandon => GoalHeadChange::Abandon,
                }),
                Cause::Import => Self::Import,
                Cause::Evolution => Self::Evolution,
                Cause::Erasure => Self::Erasure,
            }
        }
    }

    #[derive(serde::Deserialize)]
    struct Vector {
        #[serde(rename = "in")]
        input: (Cause, bool, bool),
        out: bool,
    }

    fn version(state: GoalState) -> GoalHeadVersion {
        GoalHeadVersion {
            goal: GoalId::new(uuid::Uuid::now_v7()),
            state,
        }
    }

    // `Proxiima.Goals.headMoveShape`: every vector is replayed through the
    // only constructor, and `Proxiima.Goals.every_head_move_names_a_head`
    // holds for each cause.
    #[test]
    fn head_move_shapes_match_ledger_vectors() {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/ledger_vectors.json"))
                .expect("ledger vectors are valid JSON");
        let rows: Vec<Vector> =
            serde_json::from_value(vectors["Proxiima.Goals.headMoveShape"].clone())
                .expect("the ledger emits head move shapes");
        assert_eq!(rows.len(), 13 * 4, "ten writes, import, evolution, erasure");
        let owner = OwnerId::new(uuid::Uuid::now_v7());
        let series = GoalHandle::new(uuid::Uuid::now_v7());
        for Vector {
            input: (cause, prior, current),
            out,
        } in rows
        {
            let cause = GoalHeadCause::from(cause);
            assert_eq!(
                cause.admits(prior, current),
                out,
                "{cause:?} {prior} {current}"
            );
            let built = GoalHeadMove::new(
                owner,
                series,
                prior.then(|| version(GoalState::Active)),
                current.then(|| version(GoalState::Active)),
                cause,
            );
            assert_eq!(built.is_ok(), out, "{cause:?} {prior} {current}");
            if !prior && !current {
                assert!(!out, "no move names neither head");
            }
        }
    }

    #[test]
    fn a_move_that_keeps_its_head_is_refused() {
        let head = version(GoalState::Active);
        let refused = GoalHeadMove::new(
            OwnerId::new(uuid::Uuid::now_v7()),
            GoalHandle::new(uuid::Uuid::now_v7()),
            Some(head),
            Some(head),
            GoalHeadCause::Evolution,
        );
        assert!(refused.is_err());
    }
}
