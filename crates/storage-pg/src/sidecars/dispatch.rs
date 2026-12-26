use super::{
    GoalId, MemoryId, PayloadKind, PgGoalSidecar, PgMemoryPayload, PgMemoryPayloadBatchFuture,
    PgMemoryPayloadFuture, PgMemorySidecar, PgSidecarFuture, PgSidecarReadCtx, Postgres,
    SidecarInsertPermit, SidecarPayload, StorageError, Transaction,
};

pub(super) fn insert_memory_sidecars<'t, P>(
    tx: &'t mut Transaction<'_, Postgres>,
    rows: &'t [(MemoryId, &'t SidecarPayload)],
    permit: SidecarInsertPermit,
) -> PgSidecarFuture<'t>
where
    P: PgMemorySidecar,
{
    Box::pin(async move {
        let typed = rows
            .iter()
            .map(|(memory_id, payload)| {
                let typed = payload.downcast_ref::<P>().ok_or_else(|| {
                    StorageError::ConstraintViolation(format!(
                        "sidecar payload type mismatch for {} v{} {:?}",
                        payload.schema_id.as_str(),
                        payload.schema_version.into_inner(),
                        payload.kind,
                    ))
                })?;
                Ok((*memory_id, typed))
            })
            .collect::<Result<Vec<_>, StorageError>>()?;
        P::insert_memory_sidecars(&typed, tx, permit).await
    })
}

pub(super) fn load_memory_payload<P>(
    ctx: PgSidecarReadCtx<'_>,
    memory_id: MemoryId,
) -> PgMemoryPayloadFuture<'_>
where
    P: PgMemoryPayload,
{
    P::load_memory_payload(ctx, memory_id)
}

pub(super) fn load_memory_payload_batch<'t, P>(
    ctx: PgSidecarReadCtx<'t>,
    kind: PayloadKind,
    memory_ids: &'t [MemoryId],
) -> PgMemoryPayloadBatchFuture<'t>
where
    P: PgMemoryPayload,
{
    P::load_batch(ctx, kind, memory_ids)
}

pub(super) fn insert_goal_sidecar<'t, P>(
    tx: &'t mut Transaction<'_, Postgres>,
    goal_id: GoalId,
    payload: &'t SidecarPayload,
) -> PgSidecarFuture<'t>
where
    P: PgGoalSidecar,
{
    Box::pin(async move {
        let typed = payload.downcast_ref::<P>().ok_or_else(|| {
            StorageError::ConstraintViolation(format!(
                "sidecar payload type mismatch for {} v{} {:?}",
                payload.schema_id.as_str(),
                payload.schema_version.into_inner(),
                payload.kind,
            ))
        })?;
        typed.insert_goal_sidecar(tx, goal_id).await
    })
}

pub(super) fn copy_goal_sidecar<'t, P>(
    tx: &'t mut Transaction<'_, Postgres>,
    goal_id: GoalId,
    source_goal_id: GoalId,
) -> PgSidecarFuture<'t>
where
    P: PgGoalSidecar,
{
    P::copy_goal_sidecar(tx, goal_id, source_goal_id)
}
