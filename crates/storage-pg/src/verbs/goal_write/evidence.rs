use super::{EntityKind, EvidenceTarget, GoalEvidenceRef, HashSet, StorageError};

/// The evidence a request declares: each target once, and one another store
/// holds of the kind its source read. The write reads its local targets once
/// it holds their locks.
pub(super) fn declared_evidence(
    evidence: &[GoalEvidenceRef],
) -> Result<Vec<EvidenceTarget>, StorageError> {
    let mut seen = HashSet::with_capacity(evidence.len());
    let mut out = Vec::with_capacity(evidence.len());
    for item in evidence {
        if !seen.insert(item.memory_id()) {
            return Err(StorageError::ConstraintViolation(
                "duplicate goal evidence".into(),
            ));
        }
        let elsewhere = item.remote_origin().map(|origin| origin.kind());
        match elsewhere {
            None | Some(EntityKind::Fact | EntityKind::Abstraction) => out.push(EvidenceTarget {
                memory_id: item.memory_id(),
                read_elsewhere: elsewhere.is_some(),
            }),
            Some(EntityKind::Perspective | EntityKind::Goal) => {
                return Err(StorageError::ConstraintViolation(
                    "evidence must be Fact or Abstraction".into(),
                ));
            }
        }
    }
    Ok(out)
}
