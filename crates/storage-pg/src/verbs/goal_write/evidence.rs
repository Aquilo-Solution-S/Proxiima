use super::{
    EntityKind, EvidenceTarget, GoalEvidenceRef, GoalId, HashSet, MemoryId, OwnerId, Postgres,
    StorageError, Transaction, map_err,
};
use crate::pg_enums::PgMemoryKind;
use proxiima_core::storage_ports::other_stores::ReadOrigin;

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

/// Carry evidence in its prior order, rechecking local targets. Evidence of
/// another store carries only with the caller's read of it, admitted as a pin
/// target (`Proxiima.Goals.changeFactRead`).
/// Read from the Goal row so a missing Memory cannot shorten the statement.
pub(super) async fn carried_evidence(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    goal_id: GoalId,
    store_number: u16,
    remote_reads: &[ReadOrigin],
) -> Result<Vec<EvidenceTarget>, StorageError> {
    let ids: Option<Vec<uuid::Uuid>> = sqlx::query_scalar(
        "SELECT evidence_t
           FROM proxiima_core.goal
          WHERE t = $1 AND owner_id = $2",
    )
    .bind(goal_id.into_inner())
    .bind(owner.into_inner())
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_err)?;
    let mut out = Vec::new();
    for id in ids.unwrap_or_default() {
        if proxiima_core::memory_store_number(id) == store_number {
            out.push(evidence_target(tx, GoalEvidenceRef::new(MemoryId::new(id))).await?);
            continue;
        }
        let read = remote_reads
            .iter()
            .find(|read| read.handle() == id)
            .ok_or_else(|| {
                StorageError::ConstraintViolation(
                    proxiima_core::verbs::goal_write::REMOTE_EVIDENCE_NOT_CARRIED.into(),
                )
            })?;
        read.pin_target("evidence")
            .map_err(|refused| StorageError::ConstraintViolation(refused.message))?;
        out.push(evidence_target(tx, GoalEvidenceRef::remote(*read)).await?);
    }
    Ok(out)
}
