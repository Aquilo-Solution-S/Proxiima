//! Whether the reader of a Goal version may mark that exact version achieved
//! now: `Proxiima.Goals.completionOffered`.
//!
//! The answer is the reader's own and names nothing else: `false` says
//! neither which condition failed nor whether the Goal has a child the
//! reader cannot see. It authorizes nothing. `mark_achieved` checks its
//! authority, the head, the state and every child again where it commits.

/// What a Goal read says about marking its version achieved, for its reader.
///
/// Storage fills in what its rows hold: whether the version is the live
/// head of its series with no open child, hidden ones included, and whether
/// a Goal grant of the reader works the Goal. The engine decides the rest
/// from the reader's authority and keeps only the answer, so a row that
/// reaches a host or a client carries one bool. A row nobody decided for
/// answers `false`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct GoalCompletion(Completion);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Completion {
    /// What storage read; neither part leaves the engine.
    Read {
        closable: bool,
        grant_works: bool,
    },
    Decided(bool),
}

/// The routes by which a reader's authority reaches an achievement, as the
/// write admits it (`Causa.goal_achieve_admitted`): administration of the
/// owner, which the write takes whenever the reader has it, or else the
/// reader's Goal route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AchieveRoute {
    /// The reader administers the owner; `admitted` is whether the owner
    /// gate, vetoes included, lets this request through and, for a role
    /// held through stored Group membership, whether that membership still
    /// administers the owner (`Proxiima.OwnerAuthority.recheckedAtCommit`).
    Owner { admitted: bool },
    /// The reader does not administer the owner; `admitted` is whether its
    /// Goal route (a direct principal whose Goal command the vetoes admit)
    /// could reach a grant.
    Goal { admitted: bool },
}

impl GoalCompletion {
    /// What a goal page read for one version: whether it is the Active or
    /// `InProgress` head of its series with no open child, and whether one
    /// of the reader's Goal grants at the current authority generation
    /// works the Goal.
    #[must_use]
    pub const fn read(closable: bool, grant_works: bool) -> Self {
        Self(Completion::Read {
            closable,
            grant_works,
        })
    }

    /// A row with no answer: not decided for any reader.
    #[must_use]
    pub const fn undecided() -> Self {
        Self(Completion::Decided(false))
    }

    /// Settle the answer for the reader whose route `route` is. Only a read
    /// is settled; a decided row keeps its answer.
    #[must_use]
    pub const fn decide(self, route: AchieveRoute) -> Self {
        match self.0 {
            Completion::Read {
                closable,
                grant_works,
            } => Self(Completion::Decided(completion_offered(
                closable,
                route,
                grant_works,
            ))),
            Completion::Decided(_) => self,
        }
    }

    /// Whether this reader may mark this version achieved now.
    #[must_use]
    pub const fn may_mark_achieved(self) -> bool {
        matches!(self.0, Completion::Decided(true))
    }
}

/// `Proxiima.Goals.completionOffered`: the head is live with every child
/// closed, and the route the write takes admits the reader. Nothing is
/// offered that is not closable (`Proxiima.Goals.offered_only_when_closable`).
const fn completion_offered(closable: bool, route: AchieveRoute, grant_works: bool) -> bool {
    closable
        && match route {
            AchieveRoute::Owner { admitted } => admitted,
            AchieveRoute::Goal { admitted } => admitted && grant_works,
        }
}

impl Default for GoalCompletion {
    fn default() -> Self {
        Self::undecided()
    }
}

impl std::fmt::Debug for GoalCompletion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("GoalCompletion")
            .field(&self.may_mark_achieved())
            .finish()
    }
}

impl serde::Serialize for GoalCompletion {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bool(self.may_mark_achieved())
    }
}

/// A deserialized answer is what a reader was told, never storage's parts.
impl<'de> serde::Deserialize<'de> for GoalCompletion {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        bool::deserialize(deserializer).map(|answer| Self(Completion::Decided(answer)))
    }
}

#[cfg(test)]
mod tests {
    use super::{AchieveRoute, GoalCompletion};

    // `Proxiima.Goals.completionOffered`.
    #[test]
    fn completion_matches_ledger_vectors() {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        enum Route {
            Owner,
            Goal,
        }
        #[derive(serde::Deserialize)]
        struct Vector {
            #[serde(rename = "in")]
            input: (bool, Route, bool, bool),
            out: bool,
        }
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/ledger_vectors.json"))
                .expect("ledger vectors are valid JSON");
        let rows: Vec<Vector> =
            serde_json::from_value(vectors["Proxiima.Goals.completionOffered"].clone())
                .expect("the ledger emits completion");
        assert_eq!(rows.len(), 16, "every closable, route, admission and grant");
        for Vector {
            input: (closable, route, admitted, grant_works),
            out,
        } in rows
        {
            let route = match route {
                Route::Owner => AchieveRoute::Owner { admitted },
                Route::Goal => AchieveRoute::Goal { admitted },
            };
            let answer = GoalCompletion::read(closable, grant_works).decide(route);
            assert_eq!(
                answer.may_mark_achieved(),
                out,
                "{closable} {route:?} {grant_works}"
            );
        }
    }

    #[test]
    fn a_row_shows_only_the_decided_answer() {
        let read = GoalCompletion::read(true, true);
        assert!(
            !read.may_mark_achieved(),
            "an undecided read offers nothing"
        );
        assert_eq!(
            serde_json::to_value(read).unwrap(),
            serde_json::json!(false)
        );
        assert_eq!(format!("{read:?}"), "GoalCompletion(false)");
        let decided = read.decide(AchieveRoute::Goal { admitted: true });
        assert_eq!(
            serde_json::to_value(decided).unwrap(),
            serde_json::json!(true)
        );
        // A decided answer is not decided again for another reader.
        assert_eq!(
            decided.decide(AchieveRoute::Owner { admitted: false }),
            decided
        );
    }
}
