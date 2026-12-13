//! What a Goal version states about the evidence of its series, and what its
//! row stores of it: `Proxiima.Goals.evidenceDeclaration`.
//!
//! A version's row keeps only the list its own request declared. A read of a
//! version replays its series up to that version (`Causa.replayEvidence`);
//! storage runs that fold. [`StoredEvidence::declare`] is the one place a
//! write decides what its row stores.

use crate::{GoalChangeKind, GoalId, MemoryId};

/// What a Goal version states about the evidence of its series:
/// `Proxiima.Goals.EvidenceStatement`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceStatement {
    /// Names nothing: the evidence in force stays.
    Silent,
    /// Its list is the evidence from this version on.
    Revise,
    /// Its list follows the evidence in force, without repeating a handle
    /// already in force.
    Append,
}

/// The evidence columns of one Goal version's row (`Causa.StoredRow`): the
/// list its own request declared, and whether a modify supplied an empty
/// list. [`Self::declare`] is the only way in for a Goal write, so a change
/// that may not declare evidence stores none, and of the writes only a modify
/// that supplies `[]` is marked cleared. A schema evolution that leaves a
/// revising version without a pin marks its row too (`Causa.evolvedStoredRow`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredEvidence<T> {
    statement: EvidenceStatement,
    list: Vec<T>,
    cleared: bool,
}

impl<T> StoredEvidence<T> {
    /// What the row of `change` stores for the list its request declared,
    /// `None` when the request carries none. `Proxiima.Goals.evidenceStatement`
    /// gives the statement, `Causa.persistedEvidence` the list (nothing of the
    /// evidence in force) and `Causa.storedRow` the cleared mark.
    #[must_use]
    pub fn declare(change: GoalChangeKind, declared: Option<Vec<T>>) -> Self {
        use EvidenceStatement::{Append, Revise, Silent};
        use GoalChangeKind as Change;
        let supplied = declared.is_some();
        let statement = match (change, supplied) {
            (Change::Set | Change::DecomposeChild, _) | (Change::Modify, true) => Revise,
            (Change::Modify, false)
            | (
                Change::Start | Change::Release | Change::Pause | Change::Resume | Change::Abandon,
                _,
            ) => Silent,
            (Change::Achieve, _) => Append,
        };
        // `Proxiima.Goals.mayDeclareEvidence`: a change that states anything
        // may declare (`Proxiima.Goals.evidence_stated_only_where_declarable`),
        // so a lifecycle row stores no list and reads as silent.
        let list = match change {
            Change::Set | Change::DecomposeChild | Change::Modify | Change::Achieve => {
                declared.unwrap_or_default()
            }
            Change::Start | Change::Release | Change::Pause | Change::Resume | Change::Abandon => {
                Vec::new()
            }
        };
        let cleared = change == Change::Modify && supplied && list.is_empty();
        Self {
            statement,
            list,
            cleared,
        }
    }

    /// What this version states about the evidence of its series.
    #[must_use]
    pub const fn statement(&self) -> EvidenceStatement {
        self.statement
    }

    /// The list the row stores (`goal.evidence_t`): this version's own
    /// declaration, in request order.
    #[must_use]
    pub fn list(&self) -> &[T] {
        &self.list
    }

    /// Whether the row stores the mark of a supplied empty list
    /// (`goal.evidence_cleared`).
    #[must_use]
    pub const fn cleared(&self) -> bool {
        self.cleared
    }
}

/// One handle of the evidence in force at a Goal version, with the version
/// of its series whose row declared it (`Causa.replayEvidence`). The pin is
/// that row's: a later version that only keeps the handle in force holds no
/// pin to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct DeclaredEvidence {
    pub memory: MemoryId,
    pub declared_by: GoalId,
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::{EvidenceStatement, StoredEvidence};
    use crate::GoalChangeKind;

    #[derive(Debug, Clone, Copy, serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    enum Event {
        Set,
        Decompose,
        Modify,
        Start,
        Release,
        // The statement does not depend on what a pause does with its work.
        Pause(#[allow(dead_code)] [crate::PendingWork; 1]),
        Resume,
        Achieve,
        Abandon,
    }

    impl Event {
        const fn change(self) -> GoalChangeKind {
            match self {
                Self::Set => GoalChangeKind::Set,
                Self::Decompose => GoalChangeKind::DecomposeChild,
                Self::Modify => GoalChangeKind::Modify,
                Self::Start => GoalChangeKind::Start,
                Self::Release => GoalChangeKind::Release,
                Self::Pause(_) => GoalChangeKind::Pause,
                Self::Resume => GoalChangeKind::Resume,
                Self::Achieve => GoalChangeKind::Achieve,
                Self::Abandon => GoalChangeKind::Abandon,
            }
        }

        /// A series' first version: replayed from no evidence in force.
        const fn first(self) -> bool {
            matches!(self, Self::Set | Self::Decompose)
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    enum Statement {
        Silent,
        Revise,
        Append,
    }

    impl From<EvidenceStatement> for Statement {
        fn from(statement: EvidenceStatement) -> Self {
            match statement {
                EvidenceStatement::Silent => Self::Silent,
                EvidenceStatement::Revise => Self::Revise,
                EvidenceStatement::Append => Self::Append,
            }
        }
    }

    #[derive(serde::Deserialize)]
    struct Vector<Input> {
        #[serde(rename = "in")]
        input: Input,
        out: serde_json::Value,
    }

    fn vectors<Input: serde::de::DeserializeOwned>(declaration: &str) -> Vec<Vector<Input>> {
        let ledger: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/ledger_vectors.json"))
                .expect("ledger vectors are valid JSON");
        let rows: Vec<Vector<Input>> = serde_json::from_value(ledger[declaration].clone())
            .unwrap_or_else(|err| panic!("{declaration}: {err}"));
        assert!(!rows.is_empty(), "{declaration}");
        rows
    }

    /// `Causa.replayStep`, the test's model of the fold storage runs.
    fn step(in_force: &[u8], statement: Statement, declared: &[u8]) -> Vec<u8> {
        match statement {
            Statement::Silent => in_force.to_vec(),
            Statement::Revise => declared.to_vec(),
            Statement::Append => in_force
                .iter()
                .chain(declared.iter().filter(|id| !in_force.contains(id)))
                .copied()
                .collect(),
        }
    }

    /// What a write mapping returns for one command: the statement, the row's
    /// list and its cleared mark.
    type Mapping = fn(GoalChangeKind, Option<Vec<u8>>) -> (EvidenceStatement, Vec<u8>, bool);

    fn shipped(
        change: GoalChangeKind,
        declared: Option<Vec<u8>>,
    ) -> (EvidenceStatement, Vec<u8>, bool) {
        let stored = StoredEvidence::declare(change, declared);
        (stored.statement(), stored.list().to_vec(), stored.cleared())
    }

    /// Replay the ledger's `evidenceStatement`, `mayDeclareEvidence` and
    /// `rowStatement` decisions against `mapping`: each command's statement,
    /// the list its row keeps, and that the row decoded alone replays as the
    /// statement (`Causa.decoded_row_replays_as_stated`). Names the first
    /// command the mapping gets wrong.
    fn replay(mapping: Mapping) -> Result<usize, String> {
        let may_declare: Vec<(GoalChangeKind, bool)> =
            vectors::<(Event,)>("Proxiima.Goals.mayDeclareEvidence")
                .into_iter()
                .map(|row| (row.input.0.change(), row.out.as_bool().expect("boolean")))
                .collect();
        let decode: HashMap<(bool, bool, bool), Statement> =
            vectors::<(bool, bool, bool)>("Proxiima.Goals.rowStatement")
                .into_iter()
                .map(|row| {
                    (
                        row.input,
                        serde_json::from_value(row.out).expect("a statement"),
                    )
                })
                .collect();
        let in_force: &[u8] = &[7, 1];
        let mut replayed = 0;
        for row in vectors::<(Event, bool)>("Proxiima.Goals.evidenceStatement") {
            let (event, supplied) = row.input;
            let expected: Statement = serde_json::from_value(row.out).expect("a statement");
            let change = event.change();
            let lists: &[Option<Vec<u8>>] = if supplied {
                &[Some(vec![1, 2]), Some(Vec::new())]
            } else {
                &[None]
            };
            for declared in lists {
                let (statement, list, cleared) = mapping(change, declared.clone());
                let at = format!("{event:?} {declared:?}");
                if Statement::from(statement) != expected {
                    return Err(format!(
                        "{at}: states {statement:?}, the ledger {expected:?}"
                    ));
                }
                let may = may_declare
                    .iter()
                    .find_map(|(kind, may)| (*kind == change).then_some(*may))
                    .ok_or_else(|| format!("{at}: no mayDeclareEvidence vector"))?;
                let kept = if may {
                    declared.clone().unwrap_or_default()
                } else {
                    Vec::new()
                };
                if list != kept {
                    return Err(format!("{at}: stores {list:?}, the ledger {kept:?}"));
                }
                let decoded =
                    decode[&(change == GoalChangeKind::Achieve, !list.is_empty(), cleared)];
                let before = if event.first() { &[][..] } else { in_force };
                if step(before, decoded, &list) != step(before, expected, &list) {
                    return Err(format!(
                        "{at}: the row decodes as {decoded:?}, the change states {expected:?}"
                    ));
                }
                replayed += 1;
            }
        }
        Ok(replayed)
    }

    // `Proxiima.Goals.evidenceStatement`, `Proxiima.Goals.mayDeclareEvidence`, `Proxiima.Goals.rowStatement`.
    #[test]
    fn the_write_mapping_replays_the_ledger_decisions() {
        // Ten commands without a list, and ten with a list each replayed
        // as `[1, 2]` and as `[]`.
        assert_eq!(replay(shipped), Ok(10 + 2 * 10));
    }

    #[test]
    fn a_wrong_write_mapping_fails_the_replay() {
        let controls: [(&str, Mapping); 5] = [
            ("lifecycle revises", |change, declared| {
                let (statement, list, cleared) = shipped(change, declared);
                match change {
                    GoalChangeKind::Start => (EvidenceStatement::Revise, list, cleared),
                    _ => (statement, list, cleared),
                }
            }),
            (
                "lifecycle copies the evidence in force",
                |change, declared| {
                    let (statement, list, cleared) = shipped(change, declared);
                    match change {
                        GoalChangeKind::Pause => (statement, vec![7, 1], cleared),
                        _ => (statement, list, cleared),
                    }
                },
            ),
            ("modify without a list revises", |change, declared| {
                let omitted = declared.is_none();
                let (statement, list, cleared) = shipped(change, declared);
                if change == GoalChangeKind::Modify && omitted {
                    (EvidenceStatement::Revise, list, cleared)
                } else {
                    (statement, list, cleared)
                }
            }),
            ("achieve revises", |change, declared| {
                let (statement, list, cleared) = shipped(change, declared);
                match change {
                    GoalChangeKind::Achieve => (EvidenceStatement::Revise, list, cleared),
                    _ => (statement, list, cleared),
                }
            }),
            ("modify `[]` is not marked cleared", |change, declared| {
                let (statement, list, _) = shipped(change, declared);
                (statement, list, false)
            }),
        ];
        for (name, control) in controls {
            assert!(replay(control).is_err(), "{name} passed the replay");
        }
    }
}
