use super::{
    EntityKind, EvidenceTarget, GoalEvidenceRef, HashSet, OwnerId, Postgres, StorageError,
    Transaction, map_err,
};
use crate::pg_enums::PgMemoryKind;

pub(super) async fn validate_evidence_in_owner(
    tx: &mut Transaction<'_, Postgres>,
    _owner: &OwnerId,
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
        out.push(evidence_target(tx, *item).await?);
    }
    Ok(out)
}

async fn evidence_target(
    tx: &mut Transaction<'_, Postgres>,
    item: GoalEvidenceRef,
) -> Result<EvidenceTarget, StorageError> {
    // Evidence must be an exact live Fact or Abstraction. Check local targets in the owner
    // transaction and use the caller's source read for other stores.
    let kind = if let Some(origin) = item.remote_origin() {
        origin.kind()
    } else {
        let stored: Option<PgMemoryKind> = sqlx::query_scalar(
            "SELECT kind FROM proxiima_core.live_memory
                 WHERE t = $1",
        )
        .bind(item.memory_id().into_inner())
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_err)?;
        let Some(stored) = stored else {
            return Err(StorageError::ConstraintViolation(
                proxiima_core::verbs::goal_write::EVIDENCE_DOES_NOT_EXIST.into(),
            ));
        };
        EntityKind::from(stored)
    };
    match kind {
        EntityKind::Fact | EntityKind::Abstraction => Ok(EvidenceTarget {
            memory_id: item.memory_id(),
        }),
        _ => Err(StorageError::ConstraintViolation(
            "evidence must be Fact or Abstraction".into(),
        )),
    }
}
